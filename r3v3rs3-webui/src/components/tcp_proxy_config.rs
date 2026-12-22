use super::http_proxy_config::{
    CircuitBreakerForm, INPUT_CLASS, LABEL_CLASS, UpstreamForm, circuit_breaker_view,
    client_cert_view, error_view, format_seconds, input_element, item_update, list_buttons,
    or_error, parse_optional_id, parse_seconds, parse_weight, select_field, select_setter,
    timeout_field_view, toggle, upstream_form_view, use_client_certs, use_entry_errors,
    use_upstream_form,
};
use super::port_config::{find_option, option_list};
use crate::i18n::use_locale;
use r3v3rs3_api::i18n::Locale;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::multiaddr::{Multiaddr, PortSpan};
use r3v3rs3_api::port::UpstreamServer;
use r3v3rs3_api::proxy::TcpProxy;
use r3v3rs3_api::proxy_protocol::ProxyProtocolVersion;
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use yew::prelude::*;

#[derive(Properties, PartialEq)]
pub struct Props {
    #[prop_or_default]
    pub proxy: TcpProxy,
    pub onchanged: Callback<Result<TcpProxy, HashMap<String, String>>>,
}

const SEND_PROXY_PROTOCOL: [(Option<ProxyProtocolVersion>, &str, &str); 3] = [
    (None, "off", "proxy_form.proxy_protocol_off"),
    (
        Some(ProxyProtocolVersion::V1),
        "v1",
        "proxy_form.proxy_protocol_v1",
    ),
    (
        Some(ProxyProtocolVersion::V2),
        "v2",
        "proxy_form.proxy_protocol_v2",
    ),
];

/// The form of one upstream server of a TCP or UDP proxy.
#[derive(Clone, PartialEq, Debug)]
pub(super) struct ServerForm {
    host: String,
    /// One port, or a range (`50000-50080`) for a proxy on a range port.
    port: String,
    tls: bool,
    weight: String,
}

impl ServerForm {
    fn new(server: &UpstreamServer) -> Self {
        let port = server.addr.port_range().map(|span| span.to_string());
        Self {
            host: server.addr.host().unwrap_or_default(),
            port: port.unwrap_or_default(),
            tls: server.addr.is_tls(),
            weight: server.weight.to_string(),
        }
    }

    fn example() -> Self {
        Self {
            host: "example.com".into(),
            port: "8080".into(),
            tls: false,
            weight: "1".into(),
        }
    }

    /// Builds the address of the server for the transport protocol, e.g.
    /// `/dns/example.com/tcp/443/tls`. `None` when the host or the port is invalid.
    fn addr(&self, protocol: &str) -> Option<Multiaddr> {
        let host = self.host.trim();
        let port = self.port.trim();
        // Port 0 can only be listened on; a server needs a real port.
        let valid = PortSpan::parse(port).is_some_and(|span| span.first != 0);
        if host.is_empty() || !valid {
            return None;
        }
        let host = if let Ok(addr) = host.parse::<Ipv4Addr>() {
            format!("/ip4/{addr}")
        } else if let Ok(addr) = host.parse::<Ipv6Addr>() {
            format!("/ip6/{addr}")
        } else {
            format!("/dns/{host}")
        };
        let tls = if self.tls { "/tls" } else { "" };
        format!("{host}/{protocol}/{port}{tls}").parse().ok()
    }
}

/// Returns the state of the server forms of a proxy, with an example server for a new proxy.
#[hook]
pub(super) fn use_server_forms(servers: &[UpstreamServer]) -> UseStateHandle<Vec<ServerForm>> {
    let forms = servers.iter().map(ServerForm::new).collect::<Vec<_>>();
    use_state(move || {
        if forms.is_empty() {
            vec![ServerForm::example()]
        } else {
            forms
        }
    })
}

#[function_component(TcpProxyConfig)]
pub fn tcp_proxy_config(props: &Props) -> Html {
    let locale = use_locale();
    let upstream_servers = use_server_forms(&props.proxy.upstream_servers);
    let client_cert = use_state(|| props.proxy.client_cert);
    let client_certs = use_client_certs();
    let connect_timeout = use_state(|| format_seconds(props.proxy.connect_timeout));
    let upstream = use_upstream_form(props.proxy.load_balancing, props.proxy.health_check.clone());
    let circuit_breaker = use_state(|| CircuitBreakerForm::new(&props.proxy.circuit_breaker));
    let proxy_protocol = use_state(|| props.proxy.proxy_protocol);

    let entry = get_proxy(
        locale,
        &upstream_servers,
        *client_cert,
        &connect_timeout,
        &upstream,
        &circuit_breaker,
    )
    .map(|proxy| TcpProxy {
        proxy_protocol: *proxy_protocol,
        ..proxy
    });
    let errors = use_entry_errors(entry, props.onchanged.clone());

    html! {
        <>
            { servers_view(locale, &upstream_servers, &errors, true) }

            { upstream_form_view(locale, &upstream, &errors, false, false) }

            { circuit_breaker_view(locale, &circuit_breaker, &errors, "proxy_form.circuit_breaker_tcp_hint") }

            { client_cert_view(
                locale,
                select_setter(&client_cert, parse_optional_id),
                *client_cert,
                &client_certs,
            ) }

            { timeout_field_view(
                locale,
                "proxy_form.connect_timeout",
                "proxy_form.connect_timeout_hint",
                &connect_timeout,
                errors.get("connect_timeout"),
            ) }

            { select_field(
                locale.t("proxy_form.proxy_protocol"),
                select_setter(&proxy_protocol, parse_proxy_protocol),
                option_list(locale, &SEND_PROXY_PROTOCOL, *proxy_protocol),
                Some(locale.t("proxy_form.proxy_protocol_hint")),
            ) }
        </>
    }
}

/// Reads the selected version. `off` and an unknown value send no header.
fn parse_proxy_protocol(value: &str) -> Option<ProxyProtocolVersion> {
    find_option(&SEND_PROXY_PROTOCOL, value)
}

/// The server forms of a proxy. `with_tls` shows the TLS toggle of each server.
pub(super) fn servers_view(
    locale: Locale,
    servers: &UseStateHandle<Vec<ServerForm>>,
    errors: &HashMap<String, String>,
    with_tls: bool,
) -> Html {
    html! {
        <>
            <label class={LABEL_CLASS}>{locale.t("proxy_form.upstream_server")}</label>
            { for (0..servers.len()).map(|index| server_view(locale, servers, index, errors.get(&server_key(index)), with_tls)) }
        </>
    }
}

fn server_view(
    locale: Locale,
    servers: &UseStateHandle<Vec<ServerForm>>,
    index: usize,
    error: Option<&String>,
    with_tls: bool,
) -> Html {
    let Some(server) = servers.get(index) else {
        return html! {};
    };
    let host_onchange = item_update(servers, index, |server, event: Event| {
        server.host = input_element(&event).value();
    });
    let port_onchange = item_update(servers, index, |server, event: Event| {
        server.port = input_element(&event).value();
    });
    let tls_onchange = item_update(servers, index, |server, event: Event| {
        server.tls = input_element(&event).checked();
    });
    let weight_onchange = item_update(servers, index, |server, event: Event| {
        server.weight = input_element(&event).value();
    });

    html! {
        <div class="mt-2 bg-white shadow-sm p-5 border border-neutral-300 dark:border-neutral-600 dark:bg-neutral-800 rounded-md">
            <label class="block mb-2 text-sm font-medium text-neutral-900 dark:text-neutral-200">{locale.t("proxy_form.host")}</label>
            <input type="text" autocapitalize="off" placeholder="example.com" onchange={host_onchange} value={server.host.clone()} class={INPUT_CLASS} />

            <label class={LABEL_CLASS}>{locale.t("common.port")}</label>
            <input type="text" inputmode="numeric" placeholder="8080" onchange={port_onchange} value={server.port.clone()} class={INPUT_CLASS} />

            <label class={LABEL_CLASS}>{locale.t("proxy_form.weight")}</label>
            <input type="number" placeholder="1" onchange={weight_onchange} value={server.weight.clone()} max="65535" min="0" class={INPUT_CLASS} />

            if with_tls {
                <div>
                    { toggle(tls_onchange, server.tls, locale.t("proxy_form.tls"), "mt-4") }
                </div>
            }
            { error_view(error) }

            { list_buttons(servers, index, ServerForm::example) }
        </div>
    }
}

fn server_key(index: usize) -> String {
    format!("upstream_servers_{index}")
}

/// Builds the upstream servers for the transport protocol. Records an error for each invalid
/// server.
pub(super) fn parse_servers(
    locale: Locale,
    servers: &[ServerForm],
    protocol: &str,
    errors: &mut HashMap<String, String>,
) -> Vec<UpstreamServer> {
    let mut upstream_servers = Vec::new();
    for (i, server) in servers.iter().enumerate() {
        match parse_server(locale, server, protocol) {
            Ok(server) => upstream_servers.push(server),
            Err(err) => {
                errors.insert(server_key(i), err);
            }
        }
    }
    upstream_servers
}

fn parse_server(
    locale: Locale,
    server: &ServerForm,
    protocol: &str,
) -> Result<UpstreamServer, String> {
    let addr = server
        .addr(protocol)
        .ok_or_else(|| locale.t("proxy_form.invalid_server").to_string())?;
    let weight = parse_weight(locale, &server.weight)?;
    Ok(UpstreamServer {
        addr,
        weight,
        region: None,
        countries: Vec::new(),
    })
}

fn get_proxy(
    locale: Locale,
    servers: &[ServerForm],
    client_cert: Option<ShortId>,
    connect_timeout: &str,
    upstream: &UpstreamForm,
    circuit_breaker: &CircuitBreakerForm,
) -> Result<TcpProxy, HashMap<String, String>> {
    let mut errors = HashMap::new();
    let upstream_servers = parse_servers(locale, servers, "tcp", &mut errors);
    let (load_balancing, health_check) = upstream.parse(locale, false, &mut errors);
    let circuit_breaker = circuit_breaker.parse(locale, &mut errors);
    let connect_timeout = or_error(
        parse_seconds(
            locale,
            connect_timeout,
            "proxy_form.connect_timeout_name",
            1,
        ),
        "connect_timeout",
        &mut errors,
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(TcpProxy {
        upstream_servers,
        client_cert,
        connect_timeout,
        load_balancing,
        health_check,
        circuit_breaker,
        // The form component sets the selected version.
        proxy_protocol: None,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use r3v3rs3_api::upstream::{CircuitBreaker, HealthCheck, LoadBalancing};
    use std::time::Duration;

    pub(in crate::components) fn first_server_policy() -> UpstreamForm {
        UpstreamForm::new(LoadBalancing::First, &HealthCheck::default())
    }
    pub(in crate::components) fn server(host: &str, port: u16, tls: bool) -> ServerForm {
        ServerForm {
            host: host.into(),
            port: port.to_string(),
            tls,
            weight: "1".into(),
        }
    }

    #[test]
    fn server_form_builds_the_address() {
        let cases = [
            (
                server("example.com", 443, true),
                "tcp",
                "/dns/example.com/tcp/443/tls",
            ),
            (
                server("127.0.0.1", 8080, false),
                "tcp",
                "/ip4/127.0.0.1/tcp/8080",
            ),
            (server("::1", 53, false), "udp", "/ip6/::1/udp/53"),
        ];
        for (form, protocol, expected) in cases {
            let addr = form.addr(protocol).unwrap();
            assert_eq!(addr.to_string(), expected);
            assert_eq!(ServerForm::new(&UpstreamServer::new(addr)), form);
        }
        assert_eq!(server(" ", 443, false).addr("tcp"), None);
        assert_eq!(server("example.com", 0, false).addr("tcp"), None);
    }

    /// A proxy on a range port needs an upstream range, so the server form takes one, reads it
    /// back from a saved proxy, and refuses a reversed range and a range on a TLS server.
    #[test]
    fn server_form_takes_an_upstream_range() {
        let mut form = server("turn.example.com", 0, false);
        form.port = "50000-50080".into();
        let addr = form.addr("udp").unwrap();
        assert_eq!(addr.to_string(), "/dns/turn.example.com/udp/50000-50080");
        assert_eq!(ServerForm::new(&UpstreamServer::new(addr)), form);

        form.port = "50080-50000".into();
        assert_eq!(form.addr("udp"), None);
        form.port = "50000-50080".into();
        form.tls = true;
        assert_eq!(form.addr("tcp"), None);
    }

    #[test]
    fn parse_proxy_protocol_reads_the_version() {
        assert_eq!(parse_proxy_protocol("off"), None);
        assert_eq!(parse_proxy_protocol("v1"), Some(ProxyProtocolVersion::V1));
        assert_eq!(parse_proxy_protocol("v2"), Some(ProxyProtocolVersion::V2));
        assert_eq!(parse_proxy_protocol("v3"), None);
    }

    #[test]
    fn parse_optional_id_reads_none_as_no_certificate() {
        assert_eq!(parse_optional_id(""), None);
        assert_eq!(parse_optional_id("a1b2c3d"), "a1b2c3d".parse().ok());
    }

    #[test]
    fn get_proxy_keeps_the_client_cert_the_connect_timeout_and_the_policy() {
        let id = "a1b2c3d".parse().unwrap();
        let servers = [server("example.com", 443, true)];
        let upstream = first_server_policy();
        let breaker = CircuitBreakerForm::new(&CircuitBreaker::default());
        let proxy = get_proxy(Locale::En, &servers, Some(id), "3", &upstream, &breaker).unwrap();
        assert_eq!(proxy.client_cert, Some(id));
        assert_eq!(proxy.connect_timeout, Duration::from_secs(3));
        assert_eq!(proxy.load_balancing, LoadBalancing::First);

        let invalid = [server("", 443, true)];
        let errors = get_proxy(Locale::En, &invalid, None, "3", &upstream, &breaker).unwrap_err();
        assert!(errors.contains_key("upstream_servers_0"));

        let errors = get_proxy(Locale::En, &servers, None, "0", &upstream, &breaker).unwrap_err();
        assert!(errors.contains_key("connect_timeout"));
    }

    #[test]
    fn get_proxy_keeps_the_circuit_breaker_and_reports_invalid_values() {
        let servers = [server("example.com", 443, true)];
        let upstream = first_server_policy();
        let breaker = CircuitBreaker {
            enabled: true,
            failure_ratio: 25,
            min_requests: 5,
            window: Duration::from_secs(20),
            open_duration: Duration::from_secs(60),
        };
        let form = CircuitBreakerForm::new(&breaker);
        let proxy = get_proxy(Locale::En, &servers, None, "3", &upstream, &form).unwrap();
        assert_eq!(proxy.circuit_breaker, breaker);

        let invalid = CircuitBreakerForm::new(&CircuitBreaker {
            failure_ratio: 0,
            ..breaker
        });
        let errors = get_proxy(Locale::Tr, &servers, None, "3", &upstream, &invalid).unwrap_err();
        let expected = Locale::Tr.tf(
            "proxy_form.percent_range",
            &[("name", Locale::Tr.t("proxy_form.failure_ratio_name"))],
        );
        assert_eq!(errors.get("circuit_breaker"), Some(&expected));

        let invalid = CircuitBreakerForm::new(&CircuitBreaker {
            open_duration: Duration::ZERO,
            ..breaker
        });
        let errors = get_proxy(Locale::En, &servers, None, "3", &upstream, &invalid).unwrap_err();
        assert!(errors.contains_key("circuit_breaker"));
    }

    #[test]
    fn server_forms_carry_the_weight() {
        let upstream = first_server_policy();
        let breaker = CircuitBreakerForm::new(&CircuitBreaker::default());
        let with_weight = |weight: &str| ServerForm {
            weight: weight.into(),
            ..server("example.com", 443, true)
        };
        let proxy = get_proxy(
            Locale::En,
            &[with_weight(" 0 ")],
            None,
            "3",
            &upstream,
            &breaker,
        )
        .unwrap();
        assert_eq!(proxy.upstream_servers[0].weight, 0);
        assert_eq!(
            ServerForm::new(&proxy.upstream_servers[0]),
            with_weight("0")
        );

        let errors = get_proxy(
            Locale::Tr,
            &[with_weight("x")],
            None,
            "3",
            &upstream,
            &breaker,
        )
        .unwrap_err();
        assert_eq!(
            errors.get("upstream_servers_0"),
            Some(&Locale::Tr.tf("proxy_form.invalid_weight", &[("value", "x")]))
        );
    }
}
