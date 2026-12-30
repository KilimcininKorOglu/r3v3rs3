<div align="center">
<img alt="r3v3rs3 logo" src="https://github.com/KilimcininKorOglu/r3v3rs3/blob/main/logo.svg?raw=true" width="150" />

# r3v3rs3

**Reverse everything.**

A reverse proxy server with a built-in WebUI for TCP, UDP, TLS, HTTP, WebSocket and HTTP/3, and a deployment platform that runs your apps behind it, written in Rust.

[![GitHub release](https://img.shields.io/github/v/release/KilimcininKorOglu/r3v3rs3)](https://github.com/KilimcininKorOglu/r3v3rs3/releases)
[![GitHub license](https://img.shields.io/github/license/KilimcininKorOglu/r3v3rs3.svg)](https://github.com/KilimcininKorOglu/r3v3rs3/blob/main/LICENSE)
[![Rust](https://github.com/KilimcininKorOglu/r3v3rs3/actions/workflows/rust.yml/badge.svg)](https://github.com/KilimcininKorOglu/r3v3rs3/actions/workflows/rust.yml)

</div>

![The proxy list of the r3v3rs3 WebUI](https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/screenshot.png)

## Overview

### Proxying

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
- Port ranges for TCP and UDP, and a transparent mode that shows the upstream server the address of the client
- The PROXY protocol v1 and v2, received from trusted load balancers and sent to upstream servers
- Stream priority (RFC 9218) and flood limits for HTTP/2 and HTTP/3, globally and per port
- TLS 1.3 0-RTT early data on HTTPS ports, only for safe methods (RFC 8470) and with replay protection. HTTP/3 ports take no early data
- A live view of the requests with their headers, bodies and a replay button, and a list of the open connections that can close each of them

### Security and traffic control

- IP allow and deny lists per proxy and per route, by address, network or country, with automatic updates of the MaxMind GeoLite2 database. Access lists carry an IP filter and an authentication under one name
- Rate limits per client with a burst and a `Retry-After` header, limits for simultaneous requests, and a request body size limit
- Authentication in front of any site: Basic auth, Bearer tokens, built-in OpenID Connect sign-in, forward auth (oauth2-proxy, Authelia) or the panel accounts, with sign-in attempt limits
- Automatic quarantine of clients that probe for known weak paths or cause repeated errors, on every port, with a list of addresses that are never blocked
- A bot blocker for AI scrapers and crawlers
- An optional host firewall: an nftables table that opens only the ports of r3v3rs3, SSH, your apps and the ones you add
- Real client IP resolution behind eight known CDNs (Cloudflare, Fastly, Amazon CloudFront, Bunny, Gcore, KeyCDN, Imperva, Google Cloud Load Balancing) and trusted proxies. The CDN ranges refresh daily, and forged client IP headers from untrusted peers are removed
- Request and response header rules with variables such as `{client_ip}`, `{host}` and `{request_id}`, and security header profiles with a score from A+ to F
- Response compression with brotli, zstd, gzip and shared dictionaries (RFC 9842)
- An in-memory HTTP cache with ETag and Last-Modified revalidation and a purge API
- Mutual TLS: client certificate verification per port or per route, and client certificates toward upstream servers

### Certificates

- Server, client and root certificates, uploaded or self-signed
- ACME v2 (for example Let's Encrypt) with the HTTP-01, TLS-ALPN-01 and DNS-01 challenges. DNS-01 issues wildcard certificates through 12 DNS provider APIs, a webhook, an exec command with a program allowlist, or RFC 2136 with TSIG, and works with a CNAME delegation for domains of other owners
- A Certificate Transparency monitor that reports certificates for your domains that you did not order
- Certificate expiry warnings in the panel and as webhook notifications

### Operations

- A single binary with a built-in WebUI in English and Turkish, with light, dark and system themes. Configuration changes apply without a restart
- One SQLite database (`r3v3rs3.db`) for the configuration and the state, with DNS credentials, ACME accounts and app secrets encrypted by a separate key file
- An admin API with an OpenAPI document and a Swagger UI
- An MCP server at `/api/mcp` for AI clients such as Claude Code, with OAuth 2.1 or API tokens, and the `r3` command line client for scripts and terminals, which also applies YAML and JSON manifests
- Prometheus metrics at `GET /api/metrics`, a ready Grafana dashboard, and the `/healthz` and `/readyz` probes
- Alerts for high latency, error rate and request rate, and for low disk space, bandwidth, file descriptors and sockets of the host, in the panel and as webhooks
- Accounts with the `admin`, `editor` and `viewer` roles, proxy lists per account, TOTP, passkeys, API tokens and an audit log with retention
- Access and server logs with hourly file rotation, in text or JSON format, and a request ID and W3C trace context that connect a request with its log lines
- Configuration export and import, and encrypted disaster recovery backups with a copy in S3 that restore a whole server
- Zero-downtime upgrades from the installer, the panel or `systemctl reload r3-server`, and a notice in the panel when a newer release exists
- An optional worker process that serves the ports, so a crash there does not take the panel down
- Service discovery from Docker labels and etcd. Discovered proxies are read-only, and a definition that fails to become a proxy is reported in the proxy list

### Deployment platform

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
- Agent targets run apps on other servers, also as replicas of one app on several servers. The agent connects to the master over mTLS after a one-time enrollment and opens no port of its own

## Documentation

The documentation is available in [English](https://r3v3rs3.keremgok.tr/) and [Turkish](https://r3v3rs3.keremgok.tr/tr/):

- [Tutorials](https://r3v3rs3.keremgok.tr/tutorials/): step by step guides, starting with [Getting Started](https://r3v3rs3.keremgok.tr/tutorials/getting-started/)
- [Reference](https://r3v3rs3.keremgok.tr/reference/): every setting, one topic per page:
  - Proxy: [ports](https://r3v3rs3.keremgok.tr/reference/ports/), [proxies](https://r3v3rs3.keremgok.tr/reference/proxies/), [certificates and ACME](https://r3v3rs3.keremgok.tr/reference/certificates/) and [service discovery](https://r3v3rs3.keremgok.tr/reference/discovery/)
  - Apps: the [deployment platform](https://r3v3rs3.keremgok.tr/reference/platform/)
  - Server: [configuration and storage](https://r3v3rs3.keremgok.tr/reference/storage/), [host firewall](https://r3v3rs3.keremgok.tr/reference/firewall/), [server operation](https://r3v3rs3.keremgok.tr/reference/server/), [administration](https://r3v3rs3.keremgok.tr/reference/administration/) and [accounts](https://r3v3rs3.keremgok.tr/reference/accounts/)
  - Tools: [MCP and CLI](https://r3v3rs3.keremgok.tr/reference/mcp-and-cli/), [release verification](https://r3v3rs3.keremgok.tr/reference/release-verification/) and [development](https://r3v3rs3.keremgok.tr/reference/development/)

## Installation

### Server

The server runs on Linux with systemd, on x86_64 (amd64) and aarch64 (arm64). The deployment platform also needs Docker Engine. `install.sh` downloads the latest release, checks its sha256 digest, creates the admin account and starts r3v3rs3 as a systemd service:

```bash
curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash
```

The script asks for the address of the WebUI and prints the password of the `admin` account once. The default address is `127.0.0.1:46492`, which answers only on the server itself. The script takes these options:

| Option            | Effect                                                             |
|-------------------|--------------------------------------------------------------------|
| `--webui ADDR`    | Sets the address of the WebUI, for example `0.0.0.0:46492`         |
| `--password PASS` | Sets the password of the new admin account                         |
| `--version X.Y.Z` | Installs this release instead of the latest one                    |
| `--agent`         | Installs the agent of a deployment platform target, not the server |

Write the options after `bash -s --`:

```bash
curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash -s -- --webui 0.0.0.0:46492
```

The configuration is in `/etc/r3v3rs3` and the logs are in `/var/log/r3v3rs3`. [Installing on a Linux Server](https://r3v3rs3.keremgok.tr/tutorials/install-linux/) describes the service, the agent and the removal.

### Upgrade

Run the same command again. The script hands the open ports to the new version, so the sites stay up. It restarts the service only when the service file changed or the new version does not take over in time.

### Command line client

The `r3` client manages a server from Linux, macOS or Windows. The server installer also puts it on the server.

On Linux and macOS:

```bash
curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install-cli.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install-cli.ps1 | iex
```

Sign in with the address of your panel, then run a command:

```bash
r3 https://panel.example.com login
r3 https://panel.example.com proxy list
```

[MCP and the Command Line Client](https://r3v3rs3.keremgok.tr/tutorials/mcp-and-cli/) continues with API tokens for scripts and the setup of AI clients.

### Release archives

The [releases page](https://github.com/KilimcininKorOglu/r3v3rs3/releases) has the archives of the server and the client. Each release carries a signed `SHA256SUMS` file, see [Release Verification](https://r3v3rs3.keremgok.tr/reference/release-verification/), and the license texts of the third-party code.

## Running the server by hand

Without `install.sh`, put `r3-server` in a directory of your `$PATH` and create an account for the panel. The command asks for a password of at least 8 characters:

```bash
r3-server add-user admin
```

Start the server:

```bash
r3-server start
```

Open the panel at [http://localhost:46492/](http://localhost:46492/). `r3-server start --help` lists the options with their environment variables, for example `R3V3RS3_WEBUI`, `R3V3RS3_CONFIG_DIR` and `R3V3RS3_LOG_DIR`. The default configuration directory is `~/.config/r3v3rs3`, and the default log directory is `~/.local/share/r3v3rs3/logs`.

The admin API has an OpenAPI document at `/api/openapi.json` and a Swagger UI at `/api/docs/`. Both require a signed-in session. See [Admin API](https://r3v3rs3.keremgok.tr/reference/administration/#admin-api) in the documentation.

## Development

Install [rustup](https://rustup.rs/) and [trunk](https://trunkrs.dev/). `rust-toolchain.toml` names the compiler and the wasm target, and rustup installs them at the first build.

```bash
git clone https://github.com/KilimcininKorOglu/r3v3rs3
cd r3v3rs3

# Create an admin account
cargo run --bin r3-server -- add-user admin

# Start the server
make run

# In a separate terminal, serve the WebUI with live reload
cd r3v3rs3-webui
trunk serve
```

| Command                    | What it does                                                                       |
|----------------------------|------------------------------------------------------------------------------------|
| `make check-fast`          | Type-checks the workspace, for the loop between edits                              |
| `make check`               | Runs the format check, clippy, the complexity check, the tests and the WebUI build |
| `make test-runtime-docker` | Runs the Docker and deployment platform tests against the local Docker Engine      |
| `make release`             | Builds the release WebUI and the release server                                    |

[Development](https://r3v3rs3.keremgok.tr/reference/development/) describes the other checks. The repository also has a dev container.

## Changelog

r3v3rs3 follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html). [CHANGELOG.md](CHANGELOG.md) lists the changes of each release.

## Similar projects

HTTP reverse proxies written in Rust:

- [Sōzu](https://github.com/sozu-proxy/sozu)
- [rpxy](https://github.com/junkurihara/rust-rpxy)

## License

r3v3rs3 is released under the [MIT License](LICENSE).

## Credit

r3v3rs3 is based on [Taxy](https://github.com/picoHz/taxy) by picoHz.

The social preview image uses the photo by [cal gao](https://unsplash.com/@ginnta?utm_source=unsplash&utm_medium=referral&utm_content=creditCopyText) on [Unsplash](https://unsplash.com/photos/MASpFp0X2VU?utm_source=unsplash&utm_medium=referral&utm_content=creditCopyText).
