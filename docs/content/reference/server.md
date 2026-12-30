+++
title = "Server Operation"
description = "Worker processes, upgrades, HTTP limits, stream priority and metrics"
weight = 9
+++

## Worker Processes

By default the same process that runs the admin API also serves every port. With `worker_mode = "workers"` in `config.toml`, r3v3rs3 starts one worker process that serves the ports while the master process keeps the storage, the admin API, the WebUI and the deployment platform. A crash of the worker does not take the admin API down, and the master restarts the worker with a backoff. The master also replaces a worker that hangs: a worker that gives no answer for 45 seconds is killed, which closes its open connections, and a new one starts. A worker that just started has two minutes for its first answer. A new worker takes over the quarantined addresses before it accepts a connection, so a restart of the worker lifts no quarantine.

```toml
worker_mode = "workers"
```

The master sends the current configuration and the descriptors of the listening sockets to the worker over a private Unix socket, so the worker needs no access to the configuration directory. The master opens the sockets, but it never accepts a connection on them. A port that you add, change or delete while the server runs reaches the worker at once, without a restart. The status that the worker reports, its process id, its uptime and the number of its open connections, appears in the WebUI settings page and on `GET /api/workers`. A worker that stopped answering stays listed without a status until the new worker reports its own.

## Stopping the Server

`systemctl stop r3-server`, a restart and the end of the old process after an upgrade follow the same steps. The ports close first, so no new connection arrives. Then the server waits for the running work, up to `shutdown_graceful_timeout` (30 seconds by default):

- A running HTTP request gets its complete answer. Then its connection closes.
- An HTTP/1.1 or HTTP/2 connection without a running request closes at once, and an HTTP/3 connection after about one second. An HTTP/3 port refuses the new requests of an open connection, so the client can send them again on a new one.
- An event stream (`text/event-stream`) that answers a `GET` request ends at once, because it has no end of its own. A browser connects to it again by itself.
- A WebSocket does not delay the stop. It closes when the server ends.
- A TCP connection stays open until it ends or the time is over.

The WebUI, the admin API and the MCP endpoint follow the same rules, on their own address and behind a proxy. For example, a file upload to an app finishes before the server ends. With `worker_mode = "workers"` the worker follows these rules too, and the master ends after it. Until the worker ends, the address of the WebUI stays open, so a request that reaches the panel through a proxy still gets its answer. The master kills a worker that does not end about two seconds after `shutdown_graceful_timeout`.

After the running work, the server writes the audit entries and the log rows that still wait for their databases. This normally takes a moment. When a database is busy, the server waits up to 10 seconds for each of the two and then ends without the remaining entries.

An upgrade treats HTTP/3 differently. All HTTP/3 connections of a port use one UDP socket, and the new process takes it over. So the old process closes its HTTP/3 connections at once, also the ones with a running request, and the client connects to the new process.

## Zero-Downtime Upgrade

`kill -USR2 <pid>` hands the listeners to a new process. The old process starts the new binary, waits until the new process loads its state, passes the descriptors of the listening sockets over a Unix socket, and then drains its open connections and coordinates active platform background tasks (database dumps, deployments, and scheduled commands) up to `shutdown_graceful_timeout` (30 seconds by default) before it exits with status 0. During shutdown, cancellation tokens notify schedulers and running deployments to checkpoint and clean up safely, preventing broken container states or corrupt backup files.

The new process reads the configuration from the same directory, so the upgrade takes effect for every setting that `config.toml` holds. It takes over the quarantined addresses before it accepts a connection, so an upgrade lifts no quarantine. A server that stops and starts again begins with an empty quarantine.

With `worker_mode = "workers"` the upgrade is not free of downtime. The worker holds the ports, so the server hands nothing over. It finishes the running requests as in [Stopping the Server](#stopping-the-server) and starts again with the new binary under the same process id. The ports are closed until the new version serves.

With systemd, `install.sh` writes the service as `Type=notify` with `ExecReload=/bin/kill -USR2 $MAINPID`, so `systemctl reload r3-server` runs this upgrade. The server tells systemd when it is ready, and the handover moves the main process to the new one, so systemd keeps tracking the service while the old process drains. Running `install.sh` again upgrades the server this way too, and restarts the service only when its service file or a drop-in changed or the handover failed.

The handover works only inside one installation: the old process starts the new binary from the same machine and passes the descriptors to it. A Docker upgrade replaces the whole container with a new image, so it cannot hand anything over and always restarts the connections. For a restart-free upgrade in Docker, run two r3v3rs3 containers behind a load balancer and roll them one at a time. A container restart still closes the open connections gracefully, up to `shutdown_graceful_timeout`.

## In-Panel Upgrade

An admin can upgrade without a shell: the "Settings" page carries a "Server Upgrade" card. Its button reads the latest GitHub release, picks the archive of this platform, verifies the sha256 digest that the release API reports, replaces the running binary, and starts the new version with the upgrade above. The panel reloads when the new version answers. While the upgrade runs, a dialog covers the panel and shows the step of the upgrade, which `GET /api/upgrade/status` reports. An upgrade that finds no newer release answers with an error, and the running server is not changed. The audit log records the upgrade.

Only one upgrade runs at a time: a second request gets `409 upgrade_running`. The upgrade goes on when the client that started it disconnects. It fails when GitHub does not start an answer within 30 seconds, or when the download of the archive takes longer than 10 minutes.

The server also checks for a newer release on its own. The `upgrade.check_interval` setting of `config.toml`, which the "Settings" page edits, sets how often the server asks the release API (one hour by default, at least one minute). While a newer release exists, a banner on every page of the panel names it and links to the "Settings" page; the banner disappears when the server runs the newest release again.

## HTTP/2 and HTTP/3 Limits

Every server-side connection carries flood limits. The `[http2]` and `[http3]` sections of `config.toml`, which the "Settings" page edits, hold the defaults for every port:

| Setting                                  | Default | Range           | What it bounds                                                                                      |
|------------------------------------------|---------|-----------------|-----------------------------------------------------------------------------------------------------|
| `http2.max_header_list_size`             | 65536   | 1024 to 1048576 | The `HEADERS` plus CONTINUATION frames of one request, in bytes (CVE-2024-27316).                   |
| `http2.max_pending_accept_reset_streams` | 128     | 1 to 65536      | The streams a client can reset before a `GOAWAY` closes the connection (CVE-2023-44487).            |
| `http3.max_concurrent_bidi_streams`      | 100     | 1 to 100000     | The request streams one QUIC connection can open.                                                   |
| `http3.max_concurrent_uni_streams`       | 10      | 1 to 100000     | The control streams one QUIC connection can open. HTTP/3 needs three, so a lower value counts as 3. |

A request above the header limit gets its stream reset, and the port keeps serving new connections.

A port can override the defaults with its own `http2_limits` and `http3_limits` options, which the port form exposes for the HTTP and QUIC protocols. A section that stays off uses the limits of the server settings.

```toml
[http2]
max_header_list_size = 65536
max_pending_accept_reset_streams = 128

[http3]
max_concurrent_bidi_streams = 100
max_concurrent_uni_streams = 10
```

A change of the defaults rebuilds every port, so it takes effect without a restart. The HTTP/3 limits apply to new connections; an open connection keeps the limits it started with.

## Adaptive Stream Priority (RFC 9218)

r3v3rs3 implements the RFC 9218 Extensible Prioritization Scheme for HTTP to optimize multiplexed HTTP/2 and HTTP/3 connections. In high-concurrency environments, critical rendering resources (HTML documents, CSS, core JavaScript, and interactive APIs) are prioritized over bulk background downloads, images, or media streams.

### Priority Levels and Structured Fields

RFC 9218 signals priority using the `Priority` HTTP header with urgency (`u=0..7`) and an incremental flag (`i`). A valid `Priority` header of the client takes precedence over the rules below. As RFC 9218 requires, r3v3rs3 ignores a member with an out-of-range value or an unexpected type (for example `u=8` or `i=1`); a header without a valid member counts as absent.

| Urgency (`u`) | Class       | Resource Types                                    | Weight | Delivery Behavior                         |
|---------------|-------------|---------------------------------------------------|--------|-------------------------------------------|
| `0`           | Critical    | HTML entrypoints, critical security/checkout APIs | 256    | Delivered immediately with full bandwidth |
| `1`           | High        | CSS style bundles, critical JS, REST API          | 128    | High concurrency, prioritized over media  |
| `2`           | Medium-High | Web fonts (`woff2`), critical fetches             | 64     | Prioritized before visual media           |
| `3`           | Normal      | Default HTTP requests, general API                | 32     | Standard fair-share multiplexing          |
| `4`           | Medium-Low  | Favicons, non-critical sub-resources              | 16     | Delivered as capacity allows              |
| `5`           | Low         | Images (`png`, `webp`, `avif`, `jpg`)             | 8      | Incremental chunking (`i=?1`)             |
| `6`           | Background  | Video and audio streaming (`mp4`, `webm`)         | 4      | Bandwidth-paced streaming chunks          |
| `7`           | Lowest      | Telemetry, archives, background downloads         | 2      | Throttled under system congestion         |

### Priority Configuration

Turn on stream prioritization on a port, an HTTP proxy or a route. r3v3rs3 uses the first of these settings that applies:

1. The setting of the route, when the route has one. It can also turn the feature off for that route.
2. The setting of the proxy, when it is on.
3. The setting of the port (`stream_priority` in the port options). It applies to every other HTTP proxy of the port. A proxy cannot turn it off for itself, because a proxy that is off looks the same as a proxy that was never configured.

Each setting has these options:

- **Inject Priority Header (`inject_header`)**: Forwards normalized `Priority: u=..., i` headers to upstream HTTP/2 & HTTP/3 servers so upstream schedulers can schedule multiplexed frames efficiently.
- **Adaptive Concurrency (`adaptive_concurrency`)**: Limits each client to 32 concurrent background streams (`u >= 5`). A further background request of that client gets `429 Too Many Requests` with `Retry-After: 1`; other clients are not affected. Behind a trusted proxy the client is the address that the client IP settings resolve.
- **Custom MIME and Path Rules (`custom_rules`)**: Custom glob patterns (e.g. `/api/critical/*`, `image/svg+xml`) that map specific endpoints to designated urgency levels. A rule with an urgency outside 0 to 7 is refused with `invalid_priority_urgency`.

CLI commands:
```sh
# View proxy stream priority configuration
r3 proxy get-stream-priority <PROXY_ID>

# Enable adaptive priority with header injection
r3 proxy update-stream-priority <PROXY_ID> --enable true --inject-header true --adaptive-concurrency true

# View global stream priority and backpressure statistics
r3 traffic get-priority-stats
```

MCP tools: `get_proxy_stream_priority`, `update_proxy_stream_priority`, `get_traffic_priority_stats`.

### WebUI Management & Telemetry

Stream prioritization can be managed directly from the WebUI:
- **Proxy Configuration**: Under proxy advanced settings, enable *Stream Priority (RFC 9218)* and configure the *Inject Priority Header* and *Adaptive Concurrency* options.
- **Port Settings**: Enable *Stream Priority Optimization* on an HTTP, HTTPS or HTTP/3 port. The form has only this switch; set the other options of a port with the API, MCP or `r3 port update`. The form keeps them.
- **Live Traffic Telemetry**: The `/traffic` page includes a dedicated *Stream Priority* tab displaying active multiplexed streams, priority classification breakdown (Critical, Normal, Background), adaptive backpressure pacing counters, and visual percentage distribution bars.

## Metrics

`GET /api/metrics` returns the counters of the running server in the Prometheus text format (`text/plain; version=0.0.4`):

- `r3v3rs3_http_requests_total`: all proxied HTTP requests (HTTP/1.1, HTTP/2 and HTTP/3), labeled by proxy ID (`proxy="..."`) and route (`route="..."`).
- `r3v3rs3_h3_requests_total`: the HTTP/3 part of these requests, without labels. Do not add it to `r3v3rs3_http_requests_total`, because each HTTP/3 request is already in that counter.
- `r3v3rs3_rx_bytes_total`, `r3v3rs3_tx_bytes_total`: total network throughput in payload stream bytes received and transmitted to clients across all transfer encodings.
- `r3v3rs3_http_responses_by_status_total`: HTTP responses partitioned by status class (`2xx`, `3xx`, `4xx`, `5xx`).
- `r3v3rs3_upstream_errors_total`: the requests that were answered without a successful upstream response, labeled by proxy ID (`proxy="..."`) and route (`route="..."`). A request that fails because of its client is not counted: a request body that is too large (413), malformed or incomplete (400), or sent too slowly (408).
- `r3v3rs3_upstream_errors_by_kind_total`: upstream errors partitioned by failure kind (`timeout`, `connect`, `circuit_open`, `no_route`, `other`).
- `r3v3rs3_http_request_duration_seconds`: request duration latency histogram labeled by proxy ID (`proxy="..."`) and route (`route="..."`) with standard buckets (`0.005s` to `10s`), sum, and count.
- `r3v3rs3_http_request_duration_quantiles_seconds`: recent request duration quantiles (`p50`, `p95`, `p99`) in seconds.
- `r3v3rs3_tls_handshakes_total`, `r3v3rs3_tls_handshake_errors_total`: total completed and failed TLS handshakes.
- `r3v3rs3_tls_handshake_duration_seconds`: TLS handshake duration latency histogram with buckets (`0.001s` to `2.5s`), sum, and count.
- `r3v3rs3_tls_handshake_duration_quantiles_seconds`: recent TLS handshake duration quantiles (`p50`, `p95`, `p99`) in seconds.
- `r3v3rs3_cache_hits_total`, `r3v3rs3_cache_misses_total`, `r3v3rs3_cache_bypasses_total`: cache decisions (hits, misses, and uncacheable bypasses).
- `r3v3rs3_open_connections`: the open client connections. An open WebSocket is not counted.
- `r3v3rs3_process_open_fds`, `r3v3rs3_process_max_fds`: open and maximum allowed file descriptors.
- `r3v3rs3_process_resident_memory_bytes`, `r3v3rs3_process_virtual_memory_bytes`: resident and virtual memory usage in bytes.
- `r3v3rs3_event_loop_lag_seconds`: current Tokio event loop latency in seconds.
- `r3v3rs3_admin_requests_total`: the requests of the admin API, labeled by method (`method="..."`), route (`route="..."`) and status class (`status="2xx"` to `"5xx"`). The route is the route template (`/api/apps/{id}`), never the path of the request, and a method that the API does not use is `other`. A request that matches no route (a WebUI file, an unknown path) is not counted.
- `r3v3rs3_admin_request_duration_seconds`: the time until an admin API response starts, as a histogram labeled by method and route with the same buckets (`0.005s` to `10s`), sum, and count. An account with a proxy list gets no series of these two metrics.

Sending `Accept: application/json` returns the system self-monitoring metrics as a JSON object.

An admin session cookie or a valid MCP / API Bearer token authorizes the request, so a Prometheus job can scrape it with `bearer_token` while the WebUI uses its cookie. The endpoint checks an MCP token as the admin API does: a token from before the last password, TOTP or passkey change of its account gets `401`. An account with a proxy list gets the series with a `proxy` label (`r3v3rs3_http_requests_total`, `r3v3rs3_upstream_errors_total`, `r3v3rs3_http_request_duration_seconds`) only for its own proxies; the series without a `proxy` label stay the totals of the server. With worker mode, the worker serves the ports and reports its counters to the master every 15 seconds. The metrics hold the counters of the master and the worker together, and a restart of the worker does not reset them. The requests that a worker served after its last report are lost when it ends. `GET /api/workers` shows the counters without a label of the running worker alone, since its start.

### Grafana Dashboard

A production-ready Grafana dashboard is bundled directly into r3v3rs3. You can download it directly from the endpoint `GET /api/metrics/grafana` or via the **Grafana Dashboard** button on the Live Traffic page in the WebUI.

The dashboard includes 5 visual sections:
1. **Key Performance Indicators**: Total request throughput rate, active connection count, p95 request latency, cache hit ratio, TLS handshake success rate, and Tokio runtime event loop lag.
2. **Traffic & Throughput**: Protocols comparison (HTTP/1.1 & HTTP/2 vs HTTP/3), response status classes distribution (2xx, 3xx, 4xx, 5xx), and RX/TX network bandwidth.
3. **Latency & TLS Performance**: Request latency quantiles (p50, p95, p99), TLS handshake duration quantiles, and TLS handshake volume vs failure rate.
4. **Upstream Reliability & Caching**: Upstream errors breakdown by failure kind (timeout, connect, circuit breaker, no route), and cache hit/miss/bypass rates.
5. **System Health & Resources**: Resident (RSS) and Virtual (VM) process memory consumption, open file descriptors vs limits, and event loop latency.

Example Prometheus scrape configuration:

```yaml
scrape_configs:
  - job_name: 'r3v3rs3'
    metrics_path: '/api/metrics'
    scheme: 'http'
    static_configs:
      - targets: ['127.0.0.1:46492']
    authorization:
      type: Bearer
      credentials: 'YOUR_API_TOKEN'
```

### Liveness & Readiness Probes

r3v3rs3 provides unauthenticated health probe endpoints designed for container orchestrators (Kubernetes, Docker Swarm, Nomad), load balancers, and systemd watchdogs:

- `GET /healthz`: Liveness probe. Returns HTTP `200 OK` with `{"status":"ok"}` whenever the admin HTTP server is running. Used by orchestrators to know when to restart a stalled container.
- `GET /readyz`: Readiness probe. Verifies that the internal server event loop is responsive and that database storage is connected and operational. Returns HTTP `200 OK` with `{"status":"ready"}` when ready to receive traffic, or HTTP `503 Service Unavailable` with `{"status":"not_ready","message":"The server is not ready."}` during startup, database failure, or internal deadlock, and when the deployment platform is enabled but did not start. The probe needs no sign-in, so only the server log names the reason.

An admin API request waits at most 30 seconds for the server event loop. After that it fails with `503 failed_to_invoke_rpc`. The server can still apply a change that it already received, so read the setting again before you repeat the request.

### Prometheus Anomaly Alerts & Notification Center

r3v3rs3 includes an autonomous real-time anomaly detection engine that monitors live Prometheus traffic and runtime metrics, triggers alerts, dispatches webhooks, and surfaces critical issues in the built-in **Notification Center**:

- **Real-Time Evaluation Loop**: Every 10 seconds, the server assesses recent request metrics and runtime health against configured thresholds:
  - **P99 Latency Anomaly (`max_p99_latency_ms`)**: Triggers when 99th percentile response latency exceeds the limit (default `1000ms`).
  - **5xx Error Rate Anomaly (`max_5xx_percent`)**: Triggers when the percentage of 5xx server errors in the recent evaluation window exceeds the threshold (default `5%`).
  - **Traffic Surge / Spike (`max_request_rate_rps`)**: Triggers when total incoming request throughput exceeds the configured requests-per-second limit.
  - **Event Loop Lag Anomaly (`max_event_loop_lag_ms`)**: Triggers when Tokio asynchronous runtime scheduler lag exceeds the threshold (default `150ms`).
- **WebUI Notification Center**:
  - The top navigation bar features an active notification bell icon displaying a live red badge with the count of active anomaly alerts.
  - Clicking the bell opens a flyout displaying current active anomalies, their severity (`CRITICAL` or `WARNING`), current metric values vs. thresholds, and a "Dismiss Alerts" button.
- **Webhook Dispatching & Storm Prevention**:
  - Detected anomalies dispatch webhook events (`system.high_latency`, `system.high_error_rate`, `system.traffic_spike`, `system.event_loop_lag`) to configured notification endpoints.
  - An automatic 5-minute cooldown per anomaly type prevents notification flood and alert storms during persistent incidents.
- **Configuring Thresholds in WebUI**:
  - Visit **Settings** and locate the **Anomaly Alert Thresholds** card to enable/disable automated anomaly alerts and customize detection limits.

#### Admin API

- `GET /api/system/anomalies`: Returns the current snapshot of active anomalies, recent anomaly history, the metrics of the last 10-second evaluation, and active alert rules. A read does not change what the server measures.
- `GET /api/system/anomalies/rules`: Returns current anomaly alert threshold rules.
- `PUT /api/system/anomalies/rules`: Updates anomaly alert threshold rules.
- `POST /api/system/anomalies/dismiss`: Dismisses all currently active anomaly alerts.

### Threat Detection & Auto-Quarantine

r3v3rs3 monitors incoming live HTTP and TCP traffic to detect scanner probes, path exploitation attempts, and repeated client error statuses without requiring external threat feed API latency:

- **Local Behavioral Threat Detection**:
  - Automatically identifies probe patterns such as `/.env`, `/.git`, `/.aws`, `/wp-admin`, `/wp-login.php`, `/xmlrpc.php`, `/phpmyadmin`, and `/config.json`. A pattern matches only the path and the query of a request, never its host, so a host such as `phpmyadmin.example.com` does not match `/phpmyadmin`. A pattern matches whole path segments only: it ends at the end of the path or before `/`, `.`, `?`, `&` or `#`. `/.git` matches `/.git/config` and `/wp-login` matches `/wp-login.php`, but `/.git` does not match `/.github`. Each matching request counts as one violation, like a blocked status code.
  - Accumulates repeated client status violations (`404`, `403`) across a sliding time window (default: 60 seconds). Only the responses that r3v3rs3 creates itself count: an unknown host, a refused IP filter, a failed sign-in or another route policy. A `403` or `404` from an upstream application never counts, so the login page of an app does not quarantine its users.
  - Instantly quarantines offending client IPs when violations reach the threshold (default: 5 violations).
- **Allowed Addresses**:
  - The addresses and CIDR networks in `allowed_ips` are never quarantined, for example the network of the administrators. Adding an address that is in quarantine lifts its quarantine at once, and a manual quarantine of an allowed address fails with `quarantine_allowed_ip`.
- **Drop Enforcement on Every Port**:
  - Quarantined IP connections are immediately dropped at the TCP listener level before HTTP request parsing or TLS handshakes, consuming near-zero server CPU and memory.
  - On a UDP port, the packets of a quarantined IP are dropped and its open session closes, so the upstream server neither gets them nor answers.
  - On a TCP port that reads PROXY protocol headers, the source address of the header is the client: a connection whose header names a quarantined IP closes before it reaches the upstream server.
- **Webhook Alerting**:
  - Automatically triggers `security.threat_detected` webhook notifications upon IP quarantine.
- **Management & WebUI Controls**:
  - View all quarantined IPs, violation counts, and remaining quarantine times in the **Security > Quarantined IPs** tab.
  - Manually quarantine or release any IP address with a single click.
  - On the server, `sudo r3-server unblock <ip> --config-dir /etc/r3v3rs3` releases an address from the quarantine and the sign-in ban without a panel session (see [Release a Blocked Address](@/tutorials/install-linux.md#release-a-blocked-address)).
  - Change the threshold, the window, the duration, the blocked status codes, the scanner paths and the allowed addresses in the **Auto-Quarantine Settings** card of the same tab.

```toml
[auto_quarantine]
enabled = true
max_violations = 5
window_seconds = 60
ban_duration_seconds = 3600
block_status_codes = [404, 403]
allowed_ips = ["198.51.100.0/24"]
```

#### Admin API

- `GET /api/security/quarantine`: Lists all active quarantined IP entries.
- `POST /api/security/quarantine`: Manually places an IP address into quarantine (`{"ip": "...", "reason": "...", "duration_seconds": 3600}`). A quarantine lasts at most 100 years: a longer `duration_seconds` or `ban_duration_seconds` lasts 100 years, and `remaining_seconds` in the answer shows the applied duration.
- `DELETE /api/security/quarantine/{ip}`: Releases an IP address from quarantine early.
- `GET /api/security/quarantine/config`: Retrieves current auto-quarantine configuration.
- `PUT /api/security/quarantine/config`: Updates and persists auto-quarantine configuration.
