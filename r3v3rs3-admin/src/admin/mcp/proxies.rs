//! Proxies with their cache, security headers, stream priority and compression dictionaries.

use crate::admin::mcp::*;
use crate::server::rpc::proxies::{
    AddProxy, ApplyProxySecurityHeadersProfile, DeleteProxy, GetProxy, GetProxyList,
    GetProxyStatus, PurgeProxyCache, StreamPriorityMutation, UpdateProxy,
    UpdateProxyStreamPriority,
};
use r3v3rs3_api::proxy::{Proxy, ProxyEntry};

/// The `{ "proxy": {...} }` argument of `create_proxy`, in the form of the admin API.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddProxyParams {
    /// The proxy configuration, in the same form as the body of POST /api/proxies.
    pub proxy: r3v3rs3_api::proxy::Proxy,
}

/// The `{ "entry": {...} }` argument of `update_proxy`, in the form of the admin API.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateProxyParams {
    /// The id and the new configuration of the proxy, in the same form as the body of
    /// PUT /api/proxies/{id}.
    pub entry: r3v3rs3_api::proxy::ProxyEntry,
}

/// The argument of `purge_proxy_cache`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct PurgeProxyCacheParams {
    /// The id of the proxy.
    pub id: String,
    /// Optional URI path prefix to purge. Empty purges the entire cache.
    pub path: Option<String>,
}

/// The argument of `update_proxy_stream_priority`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SetStreamPriorityParams {
    /// The id of the proxy.
    pub id: String,
    /// Whether adaptive stream priority should be enabled.
    pub enabled: bool,
    /// Whether to inject RFC 9218 Priority headers upstream.
    pub inject_header: Option<bool>,
    /// Whether to apply adaptive concurrency backpressure.
    pub adaptive_concurrency: Option<bool>,
}

/// The arguments of `list_proxy_compression_dictionaries`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ListCompressionDictionariesParams {
    /// The id of the proxy.
    pub proxy_id: String,
}

/// The arguments of `get_proxy_compression_dictionary` and `delete_proxy_compression_dictionary`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ProxyDictIdParams {
    /// The id of the proxy.
    pub proxy_id: String,
    /// The id of the compression dictionary.
    pub dict_id: String,
}

/// The arguments of `create_proxy_compression_dictionary`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddCompressionDictionaryParams {
    /// The id of the proxy.
    pub proxy_id: String,
    /// Human-friendly display label of the dictionary.
    pub name: String,
    /// URL path match pattern sent in `Use-As-Dictionary: match="..."` (e.g. `/api/*`).
    pub match_pattern: String,
    /// Serving path on this proxy where r3v3rs3 serves the raw bytes (e.g. `/.well-known/dict/api.dict`).
    pub path: String,
    /// Raw text, schema, or binary data content of the dictionary.
    pub raw_data: String,
}

/// The arguments of `apply_proxy_security_header_profile`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ApplySecurityHeaderProfileParams {
    /// The id of the proxy.
    pub proxy_id: String,
    /// The security profile to apply: `strict`, `balanced`, `api_only`, or `spa_frontend`.
    pub profile: String,
}

fn parse_mcp_security_profile(
    s: &str,
) -> Result<r3v3rs3_api::security_headers::SecurityProfile, ErrorData> {
    use r3v3rs3_api::security_headers::SecurityProfile;
    match s.to_ascii_lowercase().as_str() {
        "strict" => Ok(SecurityProfile::Strict),
        "balanced" => Ok(SecurityProfile::Balanced),
        "api_only" | "api-only" | "api" => Ok(SecurityProfile::ApiOnly),
        "spa_frontend" | "spa-frontend" | "spa" => Ok(SecurityProfile::SpaFrontend),
        other => Err(ErrorData::invalid_params(
            format!(
                "unknown security profile '{other}'. Expected strict, balanced, api_only, or spa_frontend"
            ),
            None,
        )),
    }
}

#[tool_router(router = proxies_router, vis = "pub(super)")]
impl McpServer {
    /// The proxies with their state.
    #[tool(
        description = "List every proxy with its id, name, active flag, the ids of the ports it serves and its full configuration (`protocol` is `tcp`, `udp` or `http`; an HTTP proxy holds its `vhosts`, `routes` with upstream `servers`, headers, cache, auth and limits). Proxies created from Docker labels, etcd or the deployment platform are listed too. An account with a proxy list sees only the proxies on its list. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_proxies(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let proxies: Vec<ProxyEntry> = *self
            .state
            .call(&caller, GetProxyList)
            .await
            .map_err(tool_error)?;
        json_result(proxies)
    }

    /// One proxy by id.
    #[tool(
        description = "Show the full configuration of one proxy by its `id`. Use the output as the starting point of `update_proxy`, because that tool replaces the whole configuration. An account with a proxy list gets `id_not_found` for a proxy outside its list. Read-only; any account can call it."
    )]
    async fn get_proxy(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let proxy: ProxyEntry = *self
            .state
            .call(&caller, GetProxy { id })
            .await
            .map_err(tool_error)?;
        json_result(proxy)
    }

    /// Proxy runtime health and upstream connection status.
    #[tool(
        description = "Show the runtime state of one proxy by its `id`: whether it is configured and served, the health of each upstream server, and the resolved targets of DNS SRV upstreams. Use it to find out why a site does not answer. Read-only; any account can call it."
    )]
    async fn get_proxy_status(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let status = self
            .state
            .call(&caller, GetProxyStatus { id })
            .await
            .map_err(tool_error)?;
        json_result(status)
    }

    /// List all predefined OWASP security hardening profiles.
    #[tool(
        description = "List the built-in security header profiles (`strict`, `balanced`, `api_only`, `spa_frontend`) with the response headers each one sets (for example Content-Security-Policy, Strict-Transport-Security, X-Frame-Options). Use it to choose a profile for `apply_proxy_security_header_profile`. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_security_header_profiles(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let _ = caller_of(&parts)?;
        let profiles: Vec<r3v3rs3_api::security_headers::SecurityProfileInfo> =
            r3v3rs3_api::security_headers::SecurityProfile::all()
                .iter()
                .map(r3v3rs3_api::security_headers::SecurityProfile::to_info)
                .collect();
        json_result(profiles)
    }

    /// Analyze the security headers of an HTTP proxy and return a security audit score.
    #[tool(
        description = "Grade the response header rules configured on one HTTP proxy (`id`) from A+ to F, with the score and, for each security header, whether it is set and which risk a missing one leaves open. It reads the configuration, not live responses. Fails for TCP and UDP proxies. Read-only; any account can call it."
    )]
    async fn get_proxy_security_headers(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let entry: ProxyEntry = *self
            .state
            .call(&caller, GetProxy { id })
            .await
            .map_err(tool_error)?;

        match entry.proxy.kind {
            r3v3rs3_api::proxy::ProxyKind::Http(http) => {
                let audit =
                    r3v3rs3_api::security_headers::analyze_response_rules(&http.headers.response);
                json_result(audit)
            }
            _ => Err(ErrorData::invalid_params(
                format!("proxy {} is not an HTTP proxy", id),
                None,
            )),
        }
    }

    /// Apply a predefined OWASP security profile to an HTTP proxy.
    #[tool(
        description = "Set the security response headers of one HTTP proxy (`proxy_id`) to a built-in profile: `strict`, `balanced`, `api_only` or `spa_frontend` (see `list_security_header_profiles`). It changes the live proxy at once and returns the new grade, as `get_proxy_security_headers` gives it. A strict Content-Security-Policy can break a site that loads scripts from other origins. Needs a token with the edit scope and an editor or admin account; an editor with a proxy list changes only the proxies on its list."
    )]
    async fn apply_proxy_security_header_profile(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ApplySecurityHeaderProfileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        let profile = parse_mcp_security_profile(&params.profile)?;
        let id: ShortId = parse_id(&params.proxy_id)?;
        let audit = self
            .state
            .call(&caller, ApplyProxySecurityHeadersProfile { id, profile })
            .await
            .map_err(tool_error)?;
        json_result(*audit)
    }

    /// Returns the HTTP/2 and HTTP/3 stream priority configuration of a proxy.
    #[tool(
        description = "Show the HTTP/2 and HTTP/3 stream priority settings (RFC 9218) of one HTTP proxy (`id`): whether adaptive priority is on, whether a `Priority` header is sent upstream, and whether adaptive concurrency backpressure is on. Fails for TCP and UDP proxies. Read-only; any account can call it."
    )]
    async fn get_proxy_stream_priority(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let entry: ProxyEntry = *self
            .state
            .call(&caller, GetProxy { id })
            .await
            .map_err(tool_error)?;
        match entry.proxy.kind {
            r3v3rs3_api::proxy::ProxyKind::Http(http) => json_result(http.stream_priority),
            _ => Err(ErrorData::invalid_params(
                format!("proxy {} is not an HTTP proxy", id),
                None,
            )),
        }
    }

    /// Update the stream priority configuration of an HTTP proxy.
    #[tool(
        description = "Turn RFC 9218 adaptive stream priority on or off for one HTTP proxy (`id`, `enabled`). `inject_header` sends the `Priority` header to the upstream servers; `adaptive_concurrency` limits concurrent streams when the upstream slows down. An omitted optional flag keeps its value. Applies at once. Needs a token with the edit scope and an editor or admin account; an editor with a proxy list changes only the proxies on its list."
    )]
    async fn update_proxy_stream_priority(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SetStreamPriorityParams>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(
                &caller,
                UpdateProxyStreamPriority {
                    id,
                    mutation: StreamPriorityMutation::Patch {
                        enabled: params.enabled,
                        inject_header: params.inject_header,
                        adaptive_concurrency: params.adaptive_concurrency,
                    },
                },
            )
            .await
            .map_err(tool_error)?;
        json_result(json!({ "id": id.to_string(), "stream_priority_enabled": params.enabled }))
    }

    /// A new proxy from the JSON form of the admin API.
    #[tool(
        description = "Create a proxy and start serving it on its ports at once. `proxy` is the same JSON object as the body of POST /api/proxies: `name`, `ports` (the port ids from `list_ports`), `protocol` (`http`, `tcp` or `udp`) and the fields of that protocol on the same level, for example {\"name\": \"site\", \"ports\": [\"<port id>\"], \"protocol\": \"http\", \"vhosts\": [\"example.com\"], \"routes\": [{\"path\": \"/\", \"servers\": [{\"url\": \"http://127.0.0.1:8080/\"}]}]}; a TCP proxy takes {\"protocol\": \"tcp\", \"upstream_servers\": [{\"addr\": \"/dns/db.internal/tcp/5432\"}]}. Returns the name of the new proxy; read its id with `list_proxies`. Needs a token with the edit scope and an editor or admin account."
    )]
    async fn create_proxy(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddProxyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let proxy: Proxy = params.proxy;
        let name = proxy.name.clone();
        let owner = caller.proxies.is_some().then(|| caller.username.clone());
        self.state
            .call(
                &caller,
                AddProxy {
                    entry: proxy,
                    owner,
                },
            )
            .await
            .map_err(tool_error)?;
        json_result(json!({ "created": name }))
    }

    /// An update of a proxy from the JSON form of the admin API.
    #[tool(
        description = "Replace the whole configuration of a proxy. `entry` is the proxy object with its `id`, as `get_proxy` returns it, with your changes applied; a field you leave out falls back to its default and is lost, so always start from `get_proxy`. A basic auth user or a bearer token sent without a new secret keeps its stored hash. Applies at once. The proxy of a platform app takes the settings that the app does not set itself, such as `auth`, `ip_filter`, `rate_limit`, `headers`, `cache` and `maintenance`; they are stored with the app and stay after each deployment. A changed field that comes from the app, such as `vhosts`, `ports` or `compression`, is refused with `app_proxy_field_locked`: change it with `update_app`. A proxy from Docker labels or etcd and the proxy of a preview deployment are read-only and are refused with `proxy_read_only`. Needs a token with the edit scope and an editor or admin account; an editor with a proxy list changes only the proxies on its list."
    )]
    async fn update_proxy(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateProxyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let entry: ProxyEntry = params.entry;
        self.state
            .call(&caller, UpdateProxy { entry })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "updated": true }))
    }

    /// A deletion of a proxy.
    #[tool(
        description = "Delete a proxy by its `id`; its sites stop being served at once. A proxy that a platform app, Docker labels or etcd created is refused with `proxy_read_only`. Needs a token with the edit scope and an editor or admin account; an editor with a proxy list deletes only the proxies on its list."
    )]
    async fn delete_proxy(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(&caller, DeleteProxy { id })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }

    /// Purge cache for a proxy.
    #[tool(
        description = "Delete cached responses of one HTTP proxy (`id`) from the response cache, so the next requests go to the upstream servers. `path` limits the purge to URLs that start with that path prefix; without it the whole cache of the proxy is purged. Needs a token with the edit scope and an editor or admin account; an editor with a proxy list purges only the proxies on its list."
    )]
    async fn purge_proxy_cache(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<PurgeProxyCacheParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(
                &caller,
                PurgeProxyCache {
                    id,
                    path: params.path,
                },
            )
            .await
            .map_err(tool_error)?;
        json_result(json!({ "purged": true }))
    }

    /// List all compression dictionaries for an HTTP proxy.
    #[tool(
        description = "List the compression dictionaries of one HTTP proxy (`proxy_id`) with their id, name, URL match pattern, serving path, raw content and SHA-256 hash. A browser that fetched a dictionary sends its hash back, and the proxy then compresses matching responses against it (Compression Dictionary Transport). Fails for TCP and UDP proxies. Read-only; any account can call it."
    )]
    async fn list_proxy_compression_dictionaries(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ListCompressionDictionariesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let list = crate::admin::proxies::list_dictionaries(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(parse_id(&params.proxy_id)?),
        )
        .await
        .map_err(any_error)?;
        json_result(list.0)
    }

    /// Get a compression dictionary by proxy id and dictionary id.
    #[tool(
        description = "Show one compression dictionary of an HTTP proxy by `proxy_id` and `dict_id` (from `list_proxy_compression_dictionaries`), with its match pattern, serving path, raw content and SHA-256 hash. Read-only; any account can call it."
    )]
    async fn get_proxy_compression_dictionary(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ProxyDictIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let ids = (parse_id(&params.proxy_id)?, parse_id(&params.dict_id)?);
        let dict = crate::admin::proxies::get_dictionary(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(ids),
        )
        .await
        .map_err(any_error)?;
        json_result(dict.0)
    }

    /// Add a compression dictionary to an HTTP proxy.
    #[tool(
        description = "Add a compression dictionary to one HTTP proxy (`proxy_id`). The proxy serves `raw_data` at `path` with a `Use-As-Dictionary: match=\"<match_pattern>\"` header, computes its SHA-256 hash itself, and compresses later responses whose URL matches `match_pattern` against it. Returns the new dictionary id and its hash. Needs a token with the edit scope and an editor or admin account; an editor with a proxy list changes only the proxies on its list."
    )]
    async fn create_proxy_compression_dictionary(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddCompressionDictionaryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let proxy_id: ShortId = parse_id(&params.proxy_id)?;
        let request = r3v3rs3_api::compression_dictionary::CompressionDictionaryRequest {
            name: params.name,
            match_pattern: params.match_pattern,
            path: params.path,
            raw_data: params.raw_data,
        };
        let dict = crate::admin::proxies::create_dictionary(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(proxy_id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?
        .0;
        json_result(json!({
            "id": dict.id.to_string(),
            "sha256_sf": dict.sha256_sf,
            "created": true
        }))
    }

    /// Delete a compression dictionary from an HTTP proxy.
    #[tool(
        description = "Delete one compression dictionary (`dict_id`) from an HTTP proxy (`proxy_id`); the proxy stops serving it and stops compressing against it. Needs a token with the edit scope and an editor or admin account; an editor with a proxy list changes only the proxies on its list."
    )]
    async fn delete_proxy_compression_dictionary(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ProxyDictIdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let dict_id: ShortId = parse_id(&params.dict_id)?;
        let _deleted = crate::admin::proxies::delete_dictionary(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path((parse_id(&params.proxy_id)?, dict_id)),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "deleted": dict_id.to_string() }))
    }

    /// Show where a proxy would send a request.
    #[tool(
        description = "Run a request through a proxy definition without sending it. `request` holds `proxy` (an HTTP proxy as in `create_proxy`), `url`, optional `method` and `client_ip`. Returns whether a route matched, the route, the upstream URL or the redirect. Read-only."
    )]
    async fn preview_proxy(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let request: r3v3rs3_api::proxy::ProxyDryRunRequest = json_arg(params.request)?;
        let result = crate::admin::proxies::dry_run(axum::Extension(caller), axum::Json(request))
            .await
            .map_err(any_error)?;
        json_result(result.0)
    }
}
