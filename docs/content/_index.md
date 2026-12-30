+++
title = "r3v3rs3"
sort_by = "weight"
+++

[![GitHub release](https://img.shields.io/github/v/release/KilimcininKorOglu/r3v3rs3)](https://github.com/KilimcininKorOglu/r3v3rs3/releases)
[![GitHub license](https://img.shields.io/github/license/KilimcininKorOglu/r3v3rs3.svg)](https://github.com/KilimcininKorOglu/r3v3rs3/blob/main/LICENSE)
[![Rust](https://github.com/KilimcininKorOglu/r3v3rs3/actions/workflows/rust.yml/badge.svg)](https://github.com/KilimcininKorOglu/r3v3rs3/actions/workflows/rust.yml)

r3v3rs3 is a reverse proxy server written in Rust. It proxies TCP, UDP, TLS, HTTP and WebSocket traffic, and it accepts incoming HTTP/3 connections. It also deploys apps as containers and routes their domains through its own proxies. It is a fork of [Taxy](https://github.com/picoHz/taxy).

You configure it in a browser. One binary carries the proxy and a WebUI in English and Turkish, and every port, proxy, certificate and account is a form in that WebUI. A change applies without a restart. The same operations are available over an admin API, and r3v3rs3 can also build its proxies from Docker labels or etcd keys.

# Key Features

## Proxying

- TCP, UDP, TLS, HTTP/1.1 and HTTP/2 proxies, including HTTP upgrades and WebSocket
- HTTP/3 for incoming connections, with an `alt-svc` header so browsers learn the QUIC port. Upstream connections use HTTP/2 or HTTP/1.1, and WebTransport is not supported
- Routing by host name (exact, wildcard or regex) and path. The longest matching path wins across every proxy of a port, so the order of the proxies and routes does not change the result
- Path rewrite (strip prefix, regex replacement, add prefix), redirect rules and fixed responses
- A main domain per HTTP proxy: a request for another virtual host of the proxy gets a single 301 to the same path and query on the main domain
- Maintenance mode per HTTP proxy, custom error pages, and error page themes that several proxies share
- A route can replace the settings of its proxy: timeouts, retries, rate and concurrency limits, IP filter, authentication, access list, header rules, body size, sticky sessions, bot blocker and stream priority
- Load balancing with round robin, least connections, random, first healthy server, client IP hash, GeoIP proximity and lowest latency, and a weight per server from 0 to 65535
- Active and passive health checks, also with the gRPC health protocol, a circuit breaker, sticky sessions with a signed cookie, retries, and traffic mirroring with a percentage
- Upstream connect and request timeouts, and upstream servers from host names with several addresses or from DNS SRV records (`http+srv://` URLs), resolved again when the TTL expires
- gRPC over TLS or h2c, gRPC-Web translation for browsers, and a gRPC test console that reads the services through server reflection
- UDP client sessions with an idle timeout and at most 10,000 sessions per port
- Port ranges for TCP and UDP, and a transparent mode that shows the upstream server the address of the client ([Ports](@/reference/ports.md))
- The PROXY protocol v1 and v2, received from trusted load balancers and sent to upstream servers
- Stream priority (RFC 9218) and flood limits for HTTP/2 and HTTP/3, globally and per port
- TLS 1.3 0-RTT early data on HTTPS ports, only for safe methods (RFC 8470) and with replay protection. HTTP/3 ports take no early data
- A live view of the requests with their headers, bodies and a replay button, and a list of the open connections that can close each of them ([Proxies](@/reference/proxies.md))

## Security and traffic control

- IP allow and deny lists per proxy and per route, by address, network or country, with automatic updates of the MaxMind GeoLite2 database. Access lists carry an IP filter and an authentication under one name
- Rate limits per client with a burst and a `Retry-After` header, limits for simultaneous requests, and a request body size limit
- Authentication in front of any site: Basic auth, Bearer tokens, built-in OpenID Connect sign-in, forward auth (oauth2-proxy, Authelia) or the panel accounts, with sign-in attempt limits
- Automatic quarantine of clients that probe for known weak paths or cause repeated errors, on every port, with a list of addresses that are never blocked ([Auto-Quarantine](@/reference/server.md#threat-detection-auto-quarantine))
- A bot blocker for AI scrapers and crawlers
- An optional host firewall: an nftables table that opens only the ports of r3v3rs3, SSH, your apps and the ones you add ([Host Firewall](@/reference/firewall.md))
- Real client IP resolution behind eight known CDNs (Cloudflare, Fastly, Amazon CloudFront, Bunny, Gcore, KeyCDN, Imperva, Google Cloud Load Balancing) and trusted proxies. The CDN ranges refresh daily, and forged client IP headers from untrusted peers are removed
- Request and response header rules with variables such as `{client_ip}`, `{host}` and `{request_id}`, and security header profiles with a score from A+ to F
- Response compression with brotli, zstd, gzip and shared dictionaries (RFC 9842)
- An in-memory HTTP cache with ETag and Last-Modified revalidation and a purge API
- Mutual TLS: client certificate verification per port or per route, and client certificates toward upstream servers

## Certificates

- Server, client and root certificates, uploaded or self-signed
- ACME v2 (for example Let's Encrypt) with the HTTP-01, TLS-ALPN-01 and DNS-01 challenges. DNS-01 issues wildcard certificates through 12 DNS provider APIs, a webhook, an exec command with a program allowlist, or RFC 2136 with TSIG, and works with a CNAME delegation for domains of other owners
- A Certificate Transparency monitor that reports certificates for your domains that you did not order
- Certificate expiry warnings in the panel and as webhook notifications ([Certificates and ACME](@/reference/certificates.md))

## Operations

- A single binary with a built-in WebUI in English and Turkish, with light, dark and system themes. Configuration changes apply without a restart
- One SQLite database (`r3v3rs3.db`) for the configuration and the state, with DNS credentials, ACME accounts and app secrets encrypted by a separate key file ([Configuration and Storage](@/reference/storage.md))
- An admin API with an OpenAPI document and a Swagger UI ([Admin API](@/reference/administration.md#admin-api))
- An MCP server at `/api/mcp` for AI clients such as Claude Code, with OAuth 2.1 or API tokens, and the `r3` command line client for scripts and terminals, which also applies YAML and JSON manifests ([MCP and CLI](@/reference/mcp-and-cli.md))
- Prometheus metrics at `GET /api/metrics`, a ready Grafana dashboard, and the `/healthz` and `/readyz` probes ([Metrics](@/reference/server.md#metrics))
- Alerts for high latency, error rate and request rate, and for low disk space, bandwidth, file descriptors and sockets of the host, in the panel and as webhooks
- Accounts with the `admin`, `editor` and `viewer` roles, proxy lists per account, TOTP, passkeys, API tokens and an audit log with retention ([Accounts](@/reference/accounts.md))
- Access and server logs with hourly file rotation, in text or JSON format, and a request ID and W3C trace context that connect a request with its log lines ([Logging](@/reference/administration.md#logging))
- Configuration export and import, and encrypted disaster recovery backups with a copy in S3 that restore a whole server
- Zero-downtime upgrades from the installer, the panel or `systemctl reload r3-server`, and a notice in the panel when a newer release exists ([Zero-Downtime Upgrade](@/reference/server.md#zero-downtime-upgrade), [In-Panel Upgrade](@/reference/server.md#in-panel-upgrade))
- An optional worker process that serves the ports, so a crash there does not take the panel down ([Worker Processes](@/reference/server.md#worker-processes))
- Service discovery from Docker labels and etcd. Discovered proxies are read-only, and a definition that fails to become a proxy is reported in the proxy list ([Service Discovery](@/reference/discovery.md))

## Deployment platform

- Apps from a registry image, from a Git repository with its Dockerfile, or from the Docker Compose file of a Git repository
- Blue-green deployments that switch the proxy only after the new container passes its health check, and rollback to an earlier deployment
- r3v3rs3 routes the domains of the apps itself, orders their certificates through ACME, and applies domain and proxy settings without a new deployment
- An App Store that installs a catalog app, image or Compose, in one click. The catalog refreshes daily
- PostgreSQL, MariaDB, MySQL, MongoDB and Redis in one click, with a generated password and connection variables for the apps that use them, clones and read replicas
- Scheduled database backups with copies in S3, SFTP or rsync, restore tests, and point-in-time recovery to any second
- Git provider connections: a GitHub App that r3v3rs3 creates from a manifest, also on GitHub Enterprise Server, and OAuth apps for GitLab and Gitea. A connection lists the repositories and branches, clones private repositories and installs the push webhook
- Push webhooks from GitHub, GitLab, Gitea, Forgejo or a generic HMAC sender start a deployment, and pull requests get temporary preview deployments
- Deployment hooks, for example for database migrations. A failed hook before the deployment keeps the running version
- Manual approval of deployments, and a time window for them
- Projects and environments, encrypted environment variables, groups of variables that apps share, and generated secrets for Compose files
- A web terminal, a file manager for the volumes, volume backups, live logs and scheduled commands for each app
- CPU and memory limits, usage charts, and alerts for CPU throttling and containers that ran out of memory
- Private registries, checks for newer images with optional automatic deployment, and cleanup of old images and the build cache
- Outbound webhooks for deployments, backups, security and system events
- Agent targets run apps on other servers, also as replicas of one app on several servers. The agent connects to the master over mTLS after a one-time enrollment and opens no port of its own ([Deployment Platform](@/reference/platform.md))

# Installation

```bash
curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash
```

[Installing on a Linux Server](@/tutorials/install-linux.md) covers the options, the paths, the upgrade, the removal and manual installation via release archives.

# Development

See [Development](@/reference/development.md).

# First Setup

Create an admin account, start the server and build your first proxy with the [Getting Started](@/tutorials/getting-started.md) guide.
