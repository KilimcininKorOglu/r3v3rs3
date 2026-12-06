//! The main domain of an HTTP proxy (`canonical_domain`). The required behavior: a request for
//! another virtual host of the proxy gets one `301 Moved Permanently` (RFC 9110 15.4.2) to the
//! same path and query on the main domain, at an address that the proxy itself serves: the HTTPS
//! port of the proxy for an upgraded plain HTTP request, else the scheme and the port that the
//! client used. A request for the main domain, for a host that is not a virtual host or with an
//! invalid port is not redirected, and a main domain outside the virtual hosts is refused.

use crate::common;
use common::{
    TestPort, TestStorage, alloc_tcp_port, call, http_port_entry, http_proxy_entry, http_route,
    serve_http_upstream, with_server,
};
use r3v3rs3::certs::Cert;
use r3v3rs3::server::{
    ServerChannels,
    rpc::proxies::{AddProxy, GetProxyList, UpdateProxy},
};
use r3v3rs3_api::{
    error::Error,
    port::{PortEntry, PortOptions},
    proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind},
    tls::TlsTermination,
};
use reqwest::{
    Client, StatusCode, Url,
    header::{HOST, LOCATION},
    redirect::Policy,
};
use std::{net::SocketAddr, sync::Arc};

const MAIN: &str = "a.test";
const ALIAS: &str = "www.a.test";

/// An upstream server that answers every request with `ok`.
async fn upstream() -> anyhow::Result<Url> {
    serve_http_upstream(axum::Router::new().fallback(|| async { "ok" })).await
}

/// An HTTP proxy for `vhosts` with the main domain `canonical`. HTTPS upgrade stays on, its
/// default.
fn http_proxy(vhosts: &[&str], canonical: Option<&str>, upstream: &Url) -> HttpProxy {
    HttpProxy {
        vhosts: vhosts.iter().map(|vhost| vhost.parse().unwrap()).collect(),
        routes: vec![http_route("/", upstream.as_str(), None)],
        canonical_domain: canonical.map(|domain| domain.parse().unwrap()),
        ..Default::default()
    }
}

/// The HTTPS port `secure` with a certificate for the main domain and the alias.
fn https_port_entry(port: &TestPort) -> PortEntry {
    let mut entry = common::port_entry("secure", port.multiaddr_https());
    entry.port.opts = PortOptions {
        tls_termination: Some(TlsTermination {
            server_names: vec![MAIN.into(), ALIAS.into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    entry
}

/// A root certificate and a server certificate for the main domain and the alias.
fn certs() -> (Arc<Cert>, Arc<Cert>) {
    let root = Arc::new(Cert::new_ca().unwrap());
    let names = [MAIN.parse().unwrap(), ALIAS.parse().unwrap()];
    let cert = Arc::new(Cert::new_self_signed(&names, &root).unwrap());
    (root, cert)
}

/// A client that reaches every name of the test on the address of `port`, trusts `root` and
/// does not follow redirects. `h2` sends HTTP/2, whose requests carry no `Host` header.
fn client(port: &TestPort, root: Option<&Cert>, h2: bool) -> anyhow::Result<Client> {
    let addr = SocketAddr::new(port.socket_addr().ip(), 0);
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .resolve(MAIN, addr)
        .resolve(ALIAS, addr)
        .resolve("shop.a.test", addr);
    if let Some(root) = root {
        builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&root.pem_chain)?);
    }
    if h2 {
        builder = builder.http2_prior_knowledge();
    }
    Ok(builder.build()?)
}

fn url(scheme: &str, host: &str, port: &TestPort, path: &str) -> Url {
    format!("{scheme}://{host}:{}{path}", port.socket_addr().port())
        .parse()
        .unwrap()
}

/// The status and the parsed `Location` of a `GET` to `url`, with the `Host` header `host`.
async fn answer(
    client: &Client,
    url: Url,
    host: Option<&str>,
) -> anyhow::Result<(StatusCode, Option<Url>)> {
    let mut request = client.get(url);
    if let Some(host) = host {
        request = request.header(HOST, host);
    }
    let response = request.send().await?;
    let location = match response.headers().get(LOCATION) {
        Some(value) => Some(Url::parse(value.to_str()?)?),
        None => None,
    };
    Ok((response.status(), location))
}

#[tokio::test]
async fn an_https_alias_request_gets_one_redirect_to_the_main_domain() -> anyhow::Result<()> {
    let https = alloc_tcp_port().await?;
    let upstream = upstream().await?;
    let (root, cert) = certs();
    let config = TestStorage::builder()
        .ports(vec![https_port_entry(&https)])
        .proxies(vec![http_proxy_entry(
            "site",
            "secure",
            http_proxy(&[MAIN, ALIAS], Some(MAIN), &upstream),
        )])
        .certs(
            [(root.id, root.clone()), (cert.id, cert)]
                .into_iter()
                .collect(),
        )
        .build();
    with_server(config, |_| async move {
        // HTTP/1.1 names the host in `Host`, HTTP/2 in the URI authority.
        for h2 in [false, true] {
            let client = client(&https, Some(&root), h2)?;
            let alias = answer(&client, url("https", ALIAS, &https, "/x?y=1"), None).await?;
            let expected = url("https", MAIN, &https, "/x?y=1");
            assert_eq!(
                alias,
                (StatusCode::MOVED_PERMANENTLY, Some(expected)),
                "h2 {h2}"
            );
            let main = answer(&client, url("https", MAIN, &https, "/x"), None).await?;
            assert_eq!(main, (StatusCode::OK, None), "h2 {h2}");
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_plain_http_alias_request_goes_straight_to_the_https_main_domain() -> anyhow::Result<()> {
    let http = alloc_tcp_port().await?;
    let https = alloc_tcp_port().await?;
    let upstream = upstream().await?;
    let (root, cert) = certs();
    let mut entry = http_proxy_entry(
        "site",
        "web",
        http_proxy(&[MAIN, ALIAS], Some(MAIN), &upstream),
    );
    entry.proxy.ports.push("secure".parse()?);
    let config = TestStorage::builder()
        .ports(vec![
            http_port_entry("web", &http),
            https_port_entry(&https),
        ])
        .proxies(vec![entry])
        .certs(
            [(root.id, root.clone()), (cert.id, cert)]
                .into_iter()
                .collect(),
        )
        .build();
    with_server(config, |_| async move {
        let client = client(&http, Some(&root), false)?;
        // The HTTPS port is not 443, so the redirect must name it.
        let alias = answer(&client, url("http", ALIAS, &http, "/x?y=1"), None).await?;
        let expected = url("https", MAIN, &https, "/x?y=1");
        assert_eq!(alias, (StatusCode::MOVED_PERMANENTLY, Some(expected)));
        // Plain HTTP sent to the HTTPS port also reaches the main domain in one redirect.
        let (status, location) = answer(&client, url("http", ALIAS, &https, "/x"), None).await?;
        assert!(status.is_redirection(), "{status}");
        assert_eq!(location, Some(url("https", MAIN, &https, "/x")));
        Ok(())
    })
    .await
}

/// A proxy on one plain HTTP port for the main domain and every subdomain of it.
async fn http_only_site(canonical: Option<&str>) -> anyhow::Result<(TestPort, TestStorage)> {
    let http = alloc_tcp_port().await?;
    let upstream = upstream().await?;
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("web", &http)])
        .proxies(vec![http_proxy_entry(
            "site",
            "web",
            http_proxy(&[MAIN, "*.a.test"], canonical, &upstream),
        )])
        .build();
    Ok((http, config))
}

#[tokio::test]
async fn a_proxy_without_an_https_port_keeps_the_scheme_and_the_port() -> anyhow::Result<()> {
    let (http, config) = http_only_site(Some(MAIN)).await?;
    with_server(config, |_| async move {
        let client = client(&http, None, false)?;
        // A subdomain that matches only through the wildcard virtual host is redirected too.
        for host in [ALIAS, "shop.a.test"] {
            let got = answer(&client, url("http", host, &http, "/x?y=1"), None).await?;
            let expected = url("http", MAIN, &http, "/x?y=1");
            assert_eq!(
                got,
                (StatusCode::MOVED_PERMANENTLY, Some(expected)),
                "{host}"
            );
        }
        // A path that looks like an authority must not move the redirect to another host (an
        // open redirect). The proxy drops the empty segments of every request path, so only the
        // host, the port and the end of the path are fixed here.
        let (status, location) =
            answer(&client, url("http", ALIAS, &http, "//evil.test/x"), None).await?;
        assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
        let location = location.ok_or_else(|| anyhow::anyhow!("no Location"))?;
        assert_eq!(location.host_str(), Some(MAIN), "{location}");
        assert_eq!(
            location.port(),
            Some(http.socket_addr().port()),
            "{location}"
        );
        assert!(location.path().ends_with("/evil.test/x"), "{location}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn the_main_domain_and_hostile_hosts_are_not_redirected() -> anyhow::Result<()> {
    let (http, config) = http_only_site(Some(MAIN)).await?;
    with_server(config, |_| async move {
        let client = client(&http, None, false)?;
        let port = http.socket_addr().port();
        let mixed_case = format!("A.Test:{port}");
        let hosts = [
            mixed_case.as_str(),
            "www.a.test:99999",
            "www.a.test:abc",
            "www.a.test:0",
            "evil.test",
        ];
        for host in hosts {
            let (status, location) =
                answer(&client, url("http", MAIN, &http, "/x"), Some(host)).await?;
            assert_eq!(location, None, "{host} got {status}");
        }
        let main = answer(&client, url("http", MAIN, &http, "/x"), Some(&mixed_case)).await?;
        assert_eq!(main, (StatusCode::OK, None));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_proxy_without_a_main_domain_serves_every_virtual_host() -> anyhow::Result<()> {
    let (http, config) = http_only_site(None).await?;
    with_server(config, |_| async move {
        let client = client(&http, None, false)?;
        let alias = answer(&client, url("http", ALIAS, &http, "/x"), None).await?;
        assert_eq!(alias, (StatusCode::OK, None));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_stored_main_domain_outside_the_virtual_hosts_is_ignored() -> anyhow::Result<()> {
    // Discovered and stored proxies skip the API validation. A redirect to `b.test` would send
    // the visitors of this proxy to a host it does not serve.
    let (http, config) = http_only_site(Some("b.test")).await?;
    with_server(config, |_| async move {
        let client = client(&http, None, false)?;
        let alias = answer(&client, url("http", ALIAS, &http, "/x"), None).await?;
        assert_eq!(alias, (StatusCode::OK, None));
        Ok(())
    })
    .await
}

fn site_proxy(vhosts: &[&str], canonical: &str) -> Proxy {
    Proxy {
        ports: vec!["web".parse().unwrap()],
        kind: ProxyKind::Http(Box::new(HttpProxy {
            vhosts: vhosts.iter().map(|vhost| vhost.parse().unwrap()).collect(),
            canonical_domain: Some(canonical.parse().unwrap()),
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// Main domains that are not the DNS name of a virtual host: another host, a name that matches
/// only through a wildcard, a wildcard and an IP address.
fn refused_proxies() -> Vec<Proxy> {
    vec![
        site_proxy(&[MAIN, ALIAS], "b.test"),
        site_proxy(&[MAIN, "*.a.test"], "shop.a.test"),
        site_proxy(&[MAIN, "*.a.test"], "*.a.test"),
        site_proxy(&[MAIN, "192.0.2.1"], "192.0.2.1"),
    ]
}

/// Adding a proxy with an invalid main domain is refused and stores nothing.
async fn check_add_refused(channels: &mut ServerChannels) -> anyhow::Result<()> {
    for entry in refused_proxies() {
        let result = call(channels, AddProxy { entry, owner: None }).await?;
        assert!(
            matches!(result, Err(Error::InvalidCanonicalDomain { .. })),
            "{result:?}"
        );
    }
    assert_eq!(call(channels, GetProxyList).await??, Vec::new());
    Ok(())
}

/// Changing a stored proxy to an invalid main domain is refused and keeps the stored proxy.
async fn check_update_refused(channels: &mut ServerChannels) -> anyhow::Result<()> {
    let valid = site_proxy(&[MAIN, ALIAS], "A.TEST");
    call(
        channels,
        AddProxy {
            entry: valid,
            owner: None,
        },
    )
    .await??;
    let stored = call(channels, GetProxyList).await??;
    assert_eq!(stored.len(), 1, "the valid main domain was not stored");
    for proxy in refused_proxies() {
        let entry = ProxyEntry {
            id: stored[0].id,
            proxy,
            source: None,
            status: None,
        };
        let result = call(channels, UpdateProxy { entry }).await?;
        assert!(
            matches!(result, Err(Error::InvalidCanonicalDomain { .. })),
            "{result:?}"
        );
    }
    assert_eq!(call(channels, GetProxyList).await??, stored);
    Ok(())
}

#[tokio::test]
async fn a_main_domain_outside_the_virtual_hosts_is_refused() -> anyhow::Result<()> {
    let mut web = common::port_entry("web", "/ip4/127.0.0.1/tcp/8080/http".parse()?);
    // The test checks the stored configuration only, so the port does not listen.
    web.port.active = false;
    let config = TestStorage::builder().ports(vec![web]).build();
    with_server(config, |mut channels| async move {
        check_add_refused(&mut channels).await?;
        check_update_refused(&mut channels).await
    })
    .await
}
