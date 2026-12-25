//! Ports and the network interfaces that they can bind.

use crate::admin::mcp::*;
use crate::server::rpc::ports::{
    AddPort, DeletePort, GetNetworkInterfaceList, GetPort, GetPortList, GetPortStatus, ResetPort,
    UpdatePort,
};

/// The `{ "port": {...} }` argument of `create_port`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddPortParams {
    /// The port configuration, in the same form as the body of POST /api/ports.
    pub port: r3v3rs3_api::port::Port,
}

/// The `{ "entry": {...} }` argument of `update_port`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdatePortParams {
    /// The port entry with its id and new configuration.
    pub entry: r3v3rs3_api::port::PortEntry,
}

/// The argument of `update_port_early_data`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SetPortEarlyDataParams {
    /// The id of the port.
    pub id: String,
    /// Whether TLS 1.3 0-RTT early data should be enabled.
    pub enabled: bool,
}

/// The argument of `update_port_transparent`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SetPortTransparentParams {
    /// The id of the port.
    pub id: String,
    /// Whether the upstream servers see the client address.
    pub enabled: bool,
}

#[tool_router(router = ports_router, vis = "pub(super)")]
impl McpServer {
    /// The ports with their state.
    #[tool(
        description = "List every port (listener) of the server with its id, name, listen address in multiaddr form (for example `/ip4/0.0.0.0/tcp/443/https`), TLS termination settings and current state. A port is the listening socket; a proxy names the ids of the ports it serves in its `ports` list. Use the ids from here for the other port tools and for `create_proxy`. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_ports(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let ports: Vec<r3v3rs3_api::port::PortEntry> = *self
            .state
            .call(&caller, GetPortList)
            .await
            .map_err(tool_error)?;
        json_result(ports)
    }

    /// One port by id.
    #[tool(
        description = "Show the full configuration of one port by its `id`: name, active flag, listen address and all options, including TLS termination (server names, client certificate authentication and its CA certificates, 0-RTT early data). Use the output as the starting point of `update_port`. Read-only; any account can call it."
    )]
    async fn get_port(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let port: r3v3rs3_api::port::PortEntry = *self
            .state
            .call(&caller, GetPort { id })
            .await
            .map_err(tool_error)?;
        json_result(port)
    }

    /// Port runtime socket and TLS status.
    #[tool(
        description = "Show the runtime state of one port by its `id`: `listening`, `inactive`, `address_already_in_use`, `permission_denied`, `address_not_available` or `error`, and since when it listens. Use it after `create_port`, `update_port` or `reset_port` to confirm that the listener is up. Read-only; any account can call it."
    )]
    async fn get_port_status(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let status: r3v3rs3_api::port::PortStatus = *self
            .state
            .call(&caller, GetPortStatus { id })
            .await
            .map_err(tool_error)?;
        json_result(status)
    }

    /// Create a listening port.
    #[tool(
        description = "Create a port and start listening on it. `port` is the same JSON object as the body of POST /api/ports, for example {\"name\": \"https\", \"listen\": \"/ip4/0.0.0.0/tcp/443/https\"}; the protocol at the end of `listen` (tcp, tls, http, https, udp, quic) selects the handler. A plain TCP or UDP port can name a range such as `/ip4/0.0.0.0/udp/49160-49240` (at most 16384 ports; its proxies need upstream ranges of the same size, and each port goes to the upstream port at its position), and `opts.transparent: true` makes the upstream servers see the client address. Returns the name of the new port; read its id with `list_ports`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_port(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddPortParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let entry: r3v3rs3_api::port::Port = params.port;
        let name = entry.name.clone();
        self.state
            .call(&caller, AddPort { entry })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "created": name }))
    }

    /// Update an existing port configuration.
    #[tool(
        description = "Replace the whole configuration of an existing port. `entry` is the port object with its `id`, as `get_port` returns it, with your changes applied; fields you leave out fall back to their defaults, so start from the output of `get_port`. The new settings apply at once. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_port(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdatePortParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let entry: r3v3rs3_api::port::PortEntry = params.entry;
        self.state
            .call(&caller, UpdatePort { entry })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "updated": true }))
    }

    /// Delete a port by its id.
    #[tool(
        description = "Delete a port by its `id` and close its listener. The proxies are reloaded, so a proxy that listed the port is no longer served on it. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_port(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(&caller, DeletePort { id })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }

    /// Reset and reload listener socket of a port.
    #[tool(
        description = "End every open connection of a port by its `id` (TCP and HTTP connections close, UDP sessions are dropped). The listener keeps running and the configuration does not change; clients reconnect on their own. Use it to drop stuck or unwanted connections at once. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn reset_port(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(&caller, ResetPort { id })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "reset": id.to_string() }))
    }

    /// Turn the transparent option of a TCP or UDP port on or off.
    #[tool(
        description = "Turn the transparent option on or off for one TCP or UDP port (`id`, `enabled`). A transparent port opens its upstream connections from the client address, so the upstream server (a TURN server, for example) sees the real client IP; r3v3rs3 keeps the nftables table and policy route for the replies. It needs CAP_NET_ADMIN on the server, fails on an HTTP or QUIC port, and fails when a proxy of the port has a loopback upstream server. Other port settings stay unchanged. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_port_transparent(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SetPortTransparentParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request = r3v3rs3_api::port::SetPortTransparentRequest {
            enabled: params.enabled,
        };
        let _updated = crate::admin::ports::update_transparent(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "id": id.to_string(), "transparent": params.enabled }))
    }

    /// Enable or disable TLS 1.3 0-RTT early data on a port.
    #[tool(
        description = "Turn TLS 1.3 0-RTT early data on or off for one port (`id`, `enabled`). Early data lets a returning client send its first request in the handshake; r3v3rs3 guards it against replay. Enabling fails on a port without TLS termination and has no effect on an HTTP/3 port, which never accepts early data. Other port settings stay unchanged. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_port_early_data(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SetPortEarlyDataParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request = r3v3rs3_api::early_data::SetPortEarlyDataRequest {
            enabled: params.enabled,
        };
        let _updated = crate::admin::ports::update_early_data(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "id": id.to_string(), "early_data": params.enabled }))
    }

    /// List host network interfaces.
    #[tool(
        description = "List the network interfaces of the host with their IP addresses and MAC address, to pick the address a port listens on. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_network_interfaces(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let ifaces: Vec<r3v3rs3_api::port::NetworkInterface> = *self
            .state
            .call(&caller, GetNetworkInterfaceList)
            .await
            .map_err(tool_error)?;
        json_result(ifaces)
    }
}
