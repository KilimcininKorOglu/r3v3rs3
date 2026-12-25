+++
title = "Configuration and Storage"
description = "Where r3v3rs3 keeps its state, backups and disaster recovery"
weight = 1
+++

r3v3rs3 stores all server configuration, reverse proxy rules, ports, access lists, ACME settings, user accounts, and deployment platform data in a unified SQLite database, `r3v3rs3.db`, located in the [configuration directory](#configuration-files).

- **Unified SQLite Database (`r3v3rs3.db`)**: Atomic transactions and WAL mode ensure high concurrency, immediate durability, and rock-solid reliability across restarts. Configuration mutations for ports, reverse proxies, and access lists perform granular upserts and targeted deletions, eliminating full-table deletion churn and preserving modification timestamps on unchanged items.
- **Master Encryption Key (`r3v3rs3.key`)**: Sensitive credentials (DNS API keys, ACME account keys, Git tokens, environment secrets) are sealed with AES-256-GCM using `r3v3rs3.key` stored with strict `0600` file permissions. The secrets of the server settings (the token of the notification webhook, the MaxMind license key and the etcd password) are sealed the same way, apart from the other settings, so a copy of `r3v3rs3.db` alone does not hold them. The first start of a release after 3.10.2 seals the values that an older release stored as plain text. Without a key that opens them, the server still loads the other settings, and the sealed values stay in the database. The OIDC client secrets of proxies, access lists and the proxy settings of apps are sealed the same way inside their rows. When no key opens a client secret, the proxy still loads, the provider refuses its sign-in, and the sealed value stays in the database. A release up to 3.10.2 reads a sealed client secret as the secret itself, so after a downgrade set the client secret again or restore a backup from before the upgrade.
- **Disk File Persistence**: Certificate PEM files remain on disk under `certs/<kind>/<id>/*.pem` (with relative paths tracked in `r3v3rs3.db`). External JSON datasets (`cdn-ranges.json`, `app-store.json`, `engines.json`) remain plain files on disk for easy catalog sync.
- **Log Isolation (`log.db`)**: High-throughput tracing and request logs live in a dedicated `log.db` database to prevent write contention and bloat in `r3v3rs3.db`.
- **Automatic Legacy Migration**: If legacy configuration files (`config.toml`, `ports.toml`, `proxies.toml`, `access_lists.toml`, `acme.toml`, `dns-credentials.toml`, `accounts.toml`, `notifications.json`, or `platform.db` / `platform.key`) exist in the configuration directory, r3v3rs3 automatically migrates their contents into `r3v3rs3.db` on startup and safely renames the original files to `*.migrated`, guaranteeing zero data loss. `acme.toml` is the exception: it holds secrets in plain text, so r3v3rs3 deletes it (and an `acme.toml.migrated` of an earlier release) when its entries are sealed in the database. The other `*.migrated` files stay in the configuration directory, and r3v3rs3 does not read them again. `config.toml.migrated` and `accounts.toml.migrated` can hold secrets in plain text, for example tokens, password hashes and TOTP seeds. When you have confirmed that the settings and the accounts are complete in the panel, delete the `*.migrated` files by hand. A file that r3v3rs3 cannot parse stays in place. For `config.toml`, `ports.toml` and `proxies.toml` the server does not start until you correct the file. For the other files the server starts without their content and writes the file name and the line of the error to the server log.

The settings page of the panel manages configuration options while the server runs, applying updates immediately without requiring a process restart. The exception is `worker_mode`, which changes process clustering architecture: it can be configured in settings or CLI and takes effect on restart.

## Configuration Backup & Restore

r3v3rs3 can export its entire configuration (settings, ports, proxies, access lists, ACME configs, and storage files) to a single JSON backup file and restore it onto another server:

- **Secrets masked**: Sensitive secrets such as webhook tokens, proxy and access list password hashes, and ACME provider API keys are masked or redacted in the backup file so that backups can be stored or transmitted safely. A server keeps its own secrets when you restore a backup. If a Forward Auth URL or a server URL in the backup holds `[REDACTED]` and the server does not have that URL, the server refuses the backup and changes nothing. Write the secrets into the backup file first.
- **Accounts excluded**: User accounts are strictly excluded from the configuration backup and restore process. When restoring a backup on a server, existing admin credentials remain unchanged.
- **Platform apps excluded**: The file holds no app of the deployment platform and none of the [proxy settings of an app](@/reference/platform.md#proxy-settings-of-an-app). A [disaster recovery snapshot](#disaster-recovery-encrypted-platform-snapshots-s3) holds both.

### WebUI

Open the **Backups** page (`/backups`) and select the **Configuration Backup** tab:
- Click **Export Backup** to download the `r3v3rs3-config-backup-<timestamp>.json` file.
- Click **Restore Backup** and select a valid backup JSON file. A confirmation dialog will summarize the action before applying the configuration.

### CLI

The `r3` CLI provides dedicated commands:

```bash
# Export configuration backup to a file
$ r3 config backup -o r3v3rs3-backup.json

# Export backup to stdout (e.g. for piping or remote backup scripts)
$ r3 config backup

# Restore configuration from a file
$ r3 config restore -f r3v3rs3-backup.json

# Restore configuration from standard input
$ cat r3v3rs3-backup.json | r3 config restore -f -

# Show the settings, then save an edited copy (JSON or YAML file, or '-' for standard input)
$ r3 config get > settings.json
$ r3 config update settings.json
```

### MCP

The tools `backup_config` and `restore_config` do the same; pass the answer of `backup_config` as the `backup` argument of `restore_config`. `test_notification` (and `r3 config test-notification`) sends a test message to the saved notification webhook.

### REST API

- `GET /api/config/backup`: Returns the complete `ConfigBackup` object. Requires `admin` permission.
- `POST /api/config/restore`: Restores the configuration from a `ConfigBackup` JSON payload. Hot-reloads all ports, proxies, access lists, and settings immediately. Requires `admin` permission and records an entry in the audit log.

## Disaster Recovery & Encrypted Platform Snapshots (S3)

Unlike standard JSON configuration backups, **Disaster Recovery Snapshots** (`.r3bundle`) capture the full operational state of r3v3rs3 and its Coolify-like deployment platform in a single, AES-256-GCM encrypted bundle:

- **Complete State Included**: Contains `r3v3rs3.db` (unified SQLite database with all settings, ports, proxies, access lists, ACME certificates, user accounts, apps, deployments, databases, and environment variables), the encryption keys that open it (`r3v3rs3.key` and, when they exist, `r3v3rs3.key.old` and `r3v3rs3.key.new`), cluster sealing keys (`keys/`), TLS certificates and private keys (`certs/`), and legacy backup files if present.
- **AES-256-GCM Encryption**: Encrypted with a required user-defined passphrase, from which Argon2id derives the key with a random salt. The server reads, encrypts and restores a bundle in small pieces, so a large bundle does not use more memory. A bundle made by this release opens only on release 3.10.3 or newer. Bundles made by older releases still restore, but the server holds such a bundle in memory while it opens it and refuses one larger than 512 MiB. A backup or restore request without a passphrase is refused with `400 disaster_recovery_passphrase_required`.
- **Monitor Settings Included**: The alert rules (`anomaly_rules.json`) and the Certificate Transparency monitor (`ct_monitor.json`) are always in the bundle.
- **Local Backups on Request**: The local database backups, log archives and volume backups (the `backups/` directory of the config directory) are not in the bundle by default. If the disk of the server is lost, they are lost too. Configure an S3, SFTP or rsync target in the backup settings, or add them to the bundle: check **Include the database and volume backups on this server** in the WebUI, or use `--include-backups`, or `include_backups` in the API and MCP. The bundle then grows by their size, and the backup is refused when less than 1 GiB of the disk would stay free. A restore adds them to the backups that are already on the server. The `backups/` directory must then be on the same file system as the config directory. The data of the running volumes is never in the bundle.
- **Refused Without Server State**: A backup fails when the config directory holds no server state (for example a wrong path), or holds a database without its key file, because no server could restore such a bundle.
- **Checked Before It Applies**: A restore first unpacks the bundle into a directory inside the config directory that only the server account can read, and opens the database in it. A wrong passphrase, a damaged bundle or a bundle without the server state is refused, and no file of the server changes. Neither a backup nor a restore has a fixed size limit. A restore needs free disk space for the unpacked bundle, and for the bundle file itself when you upload it. It stops when less than 64 MiB would stay free.
- **Restarts Itself**: After a restore from the WebUI, the `r3` CLI, the API or MCP, the server answers the request and restarts itself. It first finishes the running requests, for at most `shutdown_graceful_timeout`. The restored state then replaces the old one before the database is opened. The ports are closed from the end of the restore until the server is up again. The containers of the apps keep running.
- **Automatic S3 Replication**: When remote S3 storage is configured in database backup settings, disaster recovery backups are automatically uploaded to `{prefix}/disaster-recovery/` in the remote bucket. When the upload fails, the request answers the reason (`500 s3_operation_failed`), the server log and the audit log record it, and the local backup stays in the list as local only.
- **Single-Command Disaster Recovery**: Allows restoring the entire system onto a completely fresh server with a single CLI command.

### WebUI

Open the **Backups** page (`/backups`) and select the **Platform Disaster Recovery** tab:
- Enter the encryption **Passphrase** and check **Upload to remote S3 storage**.
- Click **Create Encrypted Snapshot** to create a point-in-time `.r3bundle`.
- Download, restore, or delete existing snapshots from the table using action icon buttons.
- Click **Upload & Restore .r3bundle** to upload an existing bundle file and restore the entire server state with confirmation.
- The **Copies in S3** card lists the bundles in the S3 bucket of the backup settings, also when this server has no local copy of them. Download, restore, or delete a copy there. The card appears when the backup settings name an S3 bucket.

### Remote Administration CLI

The `r3` CLI provides full remote management parity for disaster recovery:

```bash
# List all full disaster recovery snapshots
$ r3 dr list

# Create an encrypted snapshot and replicate to remote S3
$ r3 dr create --passphrase "my-secret-passphrase"

# Also add the local database and volume backups
$ r3 dr create --passphrase "my-secret-passphrase" --include-backups

# Restore platform state from a snapshot ID
$ r3 dr restore <id> --passphrase "my-secret-passphrase"

# Download a snapshot (.r3bundle)
$ r3 dr download <id> -o backup.r3bundle

# Restore directly from a local bundle file
$ r3 dr restore-upload -f backup.r3bundle --passphrase "my-secret-passphrase"

# List the copies in the S3 bucket
$ r3 dr list-s3

# Download, restore or delete a copy in the S3 bucket
$ r3 dr download-s3 <id> -o backup.r3bundle
$ r3 dr restore-s3 <id> --passphrase "my-secret-passphrase"
$ r3 dr delete-s3 <id>
```

`r3 dr delete` deletes only the bundle on the server and keeps its S3 copy. `r3 dr delete-s3` deletes only the S3 copy. The server never deletes old S3 copies on its own.

### CLI (Single-Command Restoration on a New Server)

On a new server after installing `r3v3rs3`, stop the server first. The command refuses to restore while a process uses the database, and changes no file:

```bash
# Stop the server
$ sudo systemctl stop r3-server

# Restore entire platform state from an encrypted bundle
$ sudo r3-server disaster-recovery restore --config-dir /etc/r3v3rs3 --file backup.r3bundle --passphrase "my-secret-passphrase"

# Give the restored files to the account of the service
$ sudo chown -R r3v3rs3:r3v3rs3 /etc/r3v3rs3

# Start the server with all apps, certs, and accounts intact
$ sudo systemctl start r3-server
```

Without a bundle file, restore from the S3 bucket instead: start the new server, turn on the deployment platform, save the same S3 bucket and prefix in the backup settings, then restore the copy from the **Copies in S3** card or with `r3 dr restore-s3`. You need the passphrase of the bundle. The server answers a download or a restore only after it has the whole copy from S3. When a proxy serves the panel, set its **Request Timeout (Seconds)** higher than this takes, or use the address of the panel directly; the default is 60 seconds.

To create a disaster recovery backup via CLI:

```bash
# Create backup bundle with passphrase
$ sudo r3-server disaster-recovery backup --config-dir /etc/r3v3rs3 --output /var/backups/r3v3rs3.r3bundle --passphrase "my-secret-passphrase"
```

The server can keep running. Without `--output` the bundle goes to the `disaster-recovery` directory of the configuration directory, and the panel, the API, MCP and `r3 dr list` show it like a backup that the server made. Run the command as the account of the service then (`sudo -u r3v3rs3`), so the server can read and delete the files. A bundle at an `--output` path is not in that list. Add `--upload-s3` to also copy the bundle to `{prefix}/disaster-recovery/` in the S3 bucket of the backup settings. With this flag the command fails when no bucket is configured or the upload fails. After a failed upload the local bundle stays, and a bundle in the directory of the server is listed without an S3 copy. Add `--include-backups` to add the local database and volume backups.

### REST API

- `GET /api/disaster-recovery/backups`: Lists all disaster recovery snapshots with sizes, timestamps, and S3 status.
- `POST /api/disaster-recovery/backups`: Creates a new encrypted snapshot with the required passphrase and optional S3 replication.
- `GET /api/disaster-recovery/backups/{id}/download`: Downloads the `.r3bundle` file.
- `DELETE /api/disaster-recovery/backups/{id}`: Deletes a disaster recovery backup on the server. Its S3 copy stays.
- `POST /api/disaster-recovery/backups/{id}/restore`: Restores from a stored snapshot ID, then the server restarts itself.
- `POST /api/disaster-recovery/restore-upload`: Restores from an uploaded `.r3bundle` payload with `X-Passphrase` header, then the server restarts itself.
- `GET /api/disaster-recovery/s3/backups`: Lists the copies in the S3 bucket, newest first.
- `GET /api/disaster-recovery/s3/backups/{id}/download`: Downloads a copy from the S3 bucket.
- `POST /api/disaster-recovery/s3/backups/{id}/restore`: Restores from a copy in the S3 bucket, then the server restarts itself.
- `DELETE /api/disaster-recovery/s3/backups/{id}`: Deletes a copy in the S3 bucket. The bundle on the server stays.

The S3 routes need the deployment platform and an S3 target in the backup settings.


## Stored data

r3v3rs3 stores ACME entries in `r3v3rs3.db`. An entry holds the private key of its ACME account and the DNS provider credentials, so r3v3rs3 seals the whole entry with `r3v3rs3.key`. A copy of the database alone does not reveal them. The admin API and the WebUI never return the credentials. The ACME list shows only the provider name, for example `Let's Encrypt (DNS-01, Cloudflare)`.

Releases up to 3.10.2 stored the entries in plain text. The first start of a newer release seals them and removes the plain text from the database file. After that start, an older release cannot read the entries and does not start. To go back to an older release, restore a [disaster recovery snapshot](#disaster-recovery-encrypted-platform-snapshots-s3) that you created before the upgrade.

When the server cannot open an entry, for example because `r3v3rs3.key` belongs to another server, it starts without this entry, keeps it in the database, and writes the id of the entry and the reason to the server log.

Create ACME entries in the WebUI, with `r3 acme create` or with `POST /api/acme`, because r3v3rs3 creates the ACME account when you add an entry. The JSON of a new entry looks like this:

```json
{
  "server_url": "https://acme-v02.api.letsencrypt.org/directory",
  "contacts": ["mailto:admin@example.com"],
  "provider": "Let's Encrypt",
  "renewal_days": 60,
  "identifiers": ["example.com", "*.example.com"],
  "challenge_type": "dns-01",
  "dns_provider": {
    "provider": "cloudflare",
    "api_token": "<Cloudflare API token>"
  }
}
```

The `provider` value of `dns_provider` is `cloudflare`, `route53`, `digitalocean`, `hetzner`, `linode`, `vultr`, `gandi`, `desec`, `porkbun`, `ovh`, `azure`, `google_cloud`, `webhook`, `exec` or `rfc2136`. Route 53 uses `access_key_id` and `secret_access_key` instead of `api_token`. Porkbun uses `api_key` and `secret_api_key`. OVHcloud uses `endpoint`, `application_key`, `application_secret` and `consumer_key`. Azure DNS uses `tenant_id`, `client_id`, `client_secret` and `subscription_id`. Google Cloud DNS uses `service_account_key` and an optional `project_id`. The webhook uses `url` and an optional `token`. Exec uses `program`. RFC 2136 uses `server`, an optional `zone`, `key_name`, `key_algorithm` and `key_secret`. The Vultr API key goes in `api_token`.


## Configuration Files

The `R3V3RS3_CONFIG_DIR` environment variable or the `--config-dir` command-line option sets the configuration directory. `install.sh` uses `/etc/r3v3rs3`, which only the account of the service can open. Without a setting, r3v3rs3 uses `$XDG_CONFIG_HOME/r3v3rs3` or `$HOME/.config/r3v3rs3`.

The directory holds these files:

| Path                                                | Content                                                                                       |
|-----------------------------------------------------|-----------------------------------------------------------------------------------------------|
| `r3v3rs3.db`                                        | The settings and all other data of the server. SQLite keeps `-wal` and `-shm` files beside it |
| `r3v3rs3.key`                                       | The master encryption key. The sealed values in the database do not open without it           |
| `r3v3rs3.key.old`                                   | The key before the last [key rotation](@/reference/platform.md#key-rotation)                  |
| `r3v3rs3.key.new`                                   | The new key of a rotation that has not finished. The last step of the rotation renames it     |
| `certs/`                                            | The certificates and their private keys                                                       |
| `cdn-ranges.json`, `app-store.json`, `engines.json` | The downloaded catalogs                                                                       |
| `backups/`                                          | The backups of the databases and volumes of the platform                                      |
| `disaster-recovery/`                                | The disaster recovery snapshots                                                               |
| `compose/`                                          | The files of the Compose apps                                                                 |

Do not edit these files by hand. Change the settings in the WebUI, with the `r3` CLI, with MCP or with the API.
