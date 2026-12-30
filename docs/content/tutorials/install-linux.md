+++
title = "Installing on a Linux Server"
description = "Install r3v3rs3 as a systemd service with install.sh"
weight = 1
+++

# Installing on a Linux Server

`install.sh` downloads the release binary, checks its sha256 digest, creates the admin account and runs r3v3rs3 as a systemd service. One command installs it, and the same command upgrades it later.

## Before You Start

The script needs:

- Linux with a running systemd. It stops on another init system.
- The `x86_64` or the `aarch64` architecture. No release binary exists for another one.
- root, and the commands `curl`, `tar`, `xz`, `sha256sum`, `find` and `systemctl`.

## Step 1: Run the Script

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash
```

The script asks one question:

1. **Admin WebUI address.** The default is `127.0.0.1:46492`, so the panel answers only on the server itself. Write `0.0.0.0:46492` only when a firewall or a VPN protects that port.

The last step of an install creates the admin account `admin`. Without a `--password` option the script generates a strong random password and prints it once:

```
r3-server v2.6.7 is running.

  WebUI:    http://127.0.0.1:46492/
  Binary:   /opt/r3v3rs3/bin/r3-server
  Server:   /usr/local/bin/r3-server
  Agent:    /usr/local/bin/r3-agent
  CLI:      /usr/local/bin/r3
  Config:   /etc/r3v3rs3
  Logs:     /var/log/r3v3rs3 and journalctl -u r3-server
  Service:  systemctl status|restart|stop r3-server
  Add user: /usr/local/bin/r3-server add-user --config-dir /etc/r3v3rs3 <name>

  Admin:    admin
  Password: C579ts1HwZwMB2DpbtvhDTMk

  The script printed the password only here. Store it in a password manager now.
```

Pass `--password` to choose the password of the new account:

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh \
    | sudo bash -s -- --password s3cret-PASSWORD
```

An upgrade keeps the existing accounts and prints no password. The script opens the WebUI port in the local firewall when the address binds beyond the loopback interface: it adds a rule to a running firewalld or an active ufw, and otherwise inserts an `iptables` accept rule when a catch-all REJECT or DROP rule would block the port, and saves the rule with `netfilter-persistent` when that tool exists.

All options also work without a question, for an unattended install:

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh \
    | sudo bash -s -- --webui 0.0.0.0:46492
```

## Step 2: Check the Service

```bash
$ systemctl is-enabled r3-server
enabled
$ systemctl is-active r3-server
active
$ curl -o /dev/null -w '%{http_code}\n' http://127.0.0.1:46492/
200
```

The script writes `/etc/systemd/system/r3-server.service`:

```ini
[Service]
Type=notify
NotifyAccess=main
User=r3v3rs3
Group=r3v3rs3
SupplementaryGroups=docker
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectControlGroups=true
ReadWritePaths=/etc/r3v3rs3 /var/log/r3v3rs3 /opt/r3v3rs3/bin -/var/lib/docker/containers
Environment=R3V3RS3_CONFIG_DIR=/etc/r3v3rs3
Environment=R3V3RS3_LOG_DIR=/var/log/r3v3rs3
Environment=R3V3RS3_WEBUI=127.0.0.1:46492
Environment=MALLOC_ARENA_MAX=2
ExecStart=/opt/r3v3rs3/bin/r3-server start
ExecReload=/bin/kill -USR2 $MAINPID
KillSignal=SIGINT
Restart=on-failure
RestartSec=5
LimitNOFILE=1048576
```

`KillSignal=SIGINT` matters: r3-server shuts down gracefully on SIGINT. `LimitNOFILE=1048576` raises the file descriptor limit, because each connection needs one. `MALLOC_ARENA_MAX=2` limits glibc to two malloc arenas. Without it, glibc gives each busy thread its own arena and keeps the freed memory of every arena, so a long-running server holds more memory than it uses.

The service runs as the system user `r3v3rs3`, which the script creates, not as root. `CAP_NET_BIND_SERVICE` lets r3-server bind a port below 1024 without another setting.

The `r3v3rs3` user is not a low-privilege account on this host. It is a member of the `docker` group, and access to the Docker socket is equal to root on the host. `CAP_DAC_READ_SEARCH` and `CAP_DAC_OVERRIDE` let the server read the size of the container log files of Docker and empty them; these files belong to root. Linux cannot limit the two capabilities to one directory, so they apply to every file of the host. Someone who takes over the `r3-server` process can therefore read and change the files of the host. Run r3v3rs3 on a host that holds nothing that the server must not reach, and keep the panel off the public internet.

## Step 3: Open the Panel

The default address answers only on the server. Reach it through SSH instead of publishing the port:

```bash
$ ssh -L 46492:127.0.0.1:46492 user@your-server
```

Open [http://localhost:46492/](http://localhost:46492/) and sign in with the account of Step 1. [Getting Started](@/tutorials/getting-started.md) continues with the first port and the first proxy.

## Where the Files Are

| Path                         | Content                                                                                                                 |
|------------------------------|-------------------------------------------------------------------------------------------------------------------------|
| `/opt/r3v3rs3/bin/r3-server` | The binary of the server and the agent. The directory holds nothing else.                                               |
| `/usr/local/bin/r3-server`   | A symlink to the binary.                                                                                                |
| `/usr/local/bin/r3-agent`    | A symlink to the binary.                                                                                                |
| `/usr/local/bin/r3`          | The CLI client binary.                                                                                                  |
| `/etc/r3v3rs3`               | `r3v3rs3.db` (unified database), `r3v3rs3.key` (master encryption key) and `certs/`. The directory has the mode `0700`. |
| `/var/log/r3v3rs3`           | `log.db`, the database of the log page. The directory has the mode `0750`.                                              |

`journalctl -u r3-server` shows the server log. `/etc/r3v3rs3/r3v3rs3.db` holds configuration and operational state, and `r3v3rs3.key` holds the master encryption key, so back up the whole directory and protect the backup.

The server itself also keeps these modes: at every start it takes the other permission bits from the two directories and sets `r3v3rs3.db` and `log.db` to `0600`. It adds no bit, so a stricter mode stays. When it may not change a directory, it writes a warning to the log and starts.

The server and the agent replace their own binary at an upgrade, so the services can write `/opt/r3v3rs3/bin`. The service files no longer make `/usr/local/bin` writable for them. The two symlinks still lead to a file that the service user can replace: do not run them with `sudo` unless the command needs root. A release before 3.10.3 installed the binary in `/usr/local/bin`; run the script again to move it.

The running server also opens `/etc/r3v3rs3/control.sock` with the mode `0600`. Only root and the service user can connect to it.

## Release a Blocked Address

The auto-quarantine and the sign-in ban block a client address, and a blocked client cannot open the panel. Release the address on the server as the service user:

```bash
$ sudo -u r3v3rs3 /usr/local/bin/r3-server unblock 203.0.113.9 --config-dir /etc/r3v3rs3
203.0.113.9 released: quarantine=true login_ban=false
```

- Write the full path: the `secure_path` of sudo on RHEL, Rocky and AlmaLinux does not contain `/usr/local/bin`.

- The command talks to the running server over `control.sock`. It needs no panel session and no API token, because the file permissions decide who can use it.
- The output shows which block held the address. `login_ban` covers all blocks of [failed sign-ins](@/reference/administration.md#failed-sign-ins), on the panel and on the sites with Session authentication: the address can then sign in again, also to an account that is closed for new addresses. In workers mode the release does not reach the sites. `false` in both fields means that the address was not blocked.
- The audit log records the release with the account name `local-control`.
- Without `--config-dir`, the command reads `R3V3RS3_CONFIG_DIR` or the default directory of the current user, which is not `/etc/r3v3rs3`.
- The admin API opens the socket, so a server that runs with `--no-webui` has no socket.
- Add the address to the allowed addresses of the quarantine (see [Threat Detection & Auto-Quarantine](@/reference/server.md#threat-detection-auto-quarantine)) so it is not blocked again.

## Upgrade

Run the same command again:

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash
```

- The script replaces the binary with a rename, because the running service holds the old file open.
- It keeps the configuration and the accounts. It creates no second account.
- The WebUI question offers the address of the installed service as its default, so pressing Enter keeps it.
- It hands the open ports to the new version, so the sites stay up (see [Zero-Downtime Upgrade](@/reference/server.md#zero-downtime-upgrade)).
- It restarts the service instead when the service file or a drop-in changed, because the new process inherits the environment and the limits of the old one. It also restarts the service when the new version does not take the ports over within 90 seconds. During a restart the sites are down until the open connections end, up to `shutdown_graceful_timeout` (30 seconds by default).
- Then it waits until the WebUI answers. When the WebUI stays silent for 30 seconds, it prints `systemctl status` and the last 50 journal lines, then stops.

The script does not see a drop-in change that `systemctl daemon-reload` already loaded. Run `sudo systemctl restart r3-server` to apply such a change.

Without `--version`, the script installs the latest release. Pin a release with `--version X.Y.Z` when you upgrade a fleet in steps.

## Remove

```bash
$ sudo systemctl disable --now r3-server
$ sudo rm /etc/systemd/system/r3-server.service /usr/local/bin/r3-server /usr/local/bin/r3-agent /usr/local/bin/r3
$ sudo rm -r /opt/r3v3rs3
$ sudo systemctl daemon-reload
```

This leaves `/etc/r3v3rs3` and `/var/log/r3v3rs3`. Delete them only when you keep no certificate and no account.

## Install an Agent

An [agent target](@/reference/platform.md#agent-targets) of the deployment platform runs apps on another server. On that server Docker Engine must run. On the master, enable the platform and set `agent_port` (and `agent_host` when the agents dial another name) in the `[platform]` section of `config.toml`, then restart it. Add the target on the **Targets** page of the master, then run the command that the page shows:

```bash
$ curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh \
    | sudo bash -s -- --agent --master master.example.com:9443
```

The script asks for the enrollment token interactively without echoing it, keeping it out of process arguments and shell history. It installs the same binary and runs `r3-agent` as the systemd service `r3-agent`:

```ini
[Service]
Type=simple
User=r3v3rs3
Group=r3v3rs3
SupplementaryGroups=docker
AmbientCapabilities=CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
CapabilityBoundingSet=CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
Environment=R3V3RS3_AGENT_MASTER=master.example.com:9443
Environment=R3V3RS3_AGENT_DATA_DIR=/var/lib/r3v3rs3-agent
EnvironmentFile=-/var/lib/r3v3rs3-agent/token.env
ExecStart=/opt/r3v3rs3/bin/r3-server agent
KillSignal=SIGINT
Restart=always
RestartSec=5
```

The service does not run as root. It runs as the system user `r3v3rs3`, which the script creates, and it cannot load kernel modules. The capabilities let it manage the container logs of Docker, replace its own binary at an upgrade and keep the firewall table. The `docker` group still gives the agent full control of Docker, and that equals root access on the host.

An agent from an earlier release runs as root until you run the script again with `--agent`. An upgrade from the **Targets** page replaces only the binary and leaves the service file as it is.

The token stays in `token.env` (mode `0600`) only until the agent enrolls. The script waits up to 30 seconds for the enrollment, then deletes the file. When the enrollment fails, it prints the last 50 journal lines and stops. The **Targets** page shows the target as **Online** when the agent is connected.

To upgrade the agent, run the script again with `--agent` and without a token. To enroll the server again, create a **New token** on the **Targets** page and pass it with `--token`. To remove the agent:

```bash
$ sudo systemctl disable --now r3-agent
$ sudo rm /etc/systemd/system/r3-agent.service
$ sudo systemctl daemon-reload
```

`/var/lib/r3v3rs3-agent` holds the key of the agent and the files of its Compose apps.

## Other Install Methods

- The [releases page](https://github.com/KilimcininKorOglu/r3v3rs3/releases): pre-built release archives for a manual install. Put the binary in your `PATH` and write your own unit file.

## Next Steps

- [Getting Started](@/tutorials/getting-started.md): the first port and the first proxy.
- [Configuration Files](@/reference/storage.md#configuration-files): what each file in the config directory holds.
