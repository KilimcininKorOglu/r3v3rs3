+++
title = "Accounts"
aliases = ["/accounts/"]
description = "Roles and proxy lists of the panel accounts"
weight = 7
+++

# Accounts

Each panel account has a role. An editor or a viewer can also have a proxy list. The admin panel, the admin API and the [Admin Session](@/reference/proxies.md#admin-session) authentication of the proxies use the same accounts.

## Roles

| Action                                                                                                                                                                          | Admin       | Editor      | Editor with a proxy list             | Viewer                                  |
|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-------------|-------------|--------------------------------------|-----------------------------------------|
| Read the proxies                                                                                                                                                                | every proxy | every proxy | the proxies of its list              | every proxy, or the proxies of its list |
| Add a proxy                                                                                                                                                                     | yes         | yes         | yes, and its list gets the new proxy | no                                      |
| Change or delete a proxy, purge its cache                                                                                                                                       | yes         | yes         | the proxies of its list              | no                                      |
| Read the ports, the certificates, the ACME entries and the access lists                                                                                                         | yes         | yes         | yes                                  | yes                                     |
| Change the ports, the certificates, the ACME entries and the access lists, download a certificate, refresh the CDN IP ranges                                                    | yes         | yes         | no                                   | no                                      |
| Read or change the settings and the accounts, read the audit log                                                                                                                | yes         | no          | no                                   | no                                      |
| Read the apps, the targets, the deployments and the container logs of the deployment platform                                                                                   | yes         | yes         | no                                   | yes, without a proxy list               |
| Add, change or delete an app, read or change its environment variables, set or delete its Git token, create or delete its webhook secret, deploy an app, roll back a deployment | yes         | yes         | no                                   | no                                      |
| Add an agent target, create its enrollment token, delete it                                                                                                                     | yes         | no          | no                                   | no                                      |
| Read the passwords of a database, give its root account or a tenant a new password, delete a tenant                                                                             | yes         | no          | no                                   | no                                      |
| Read the Git provider connections, list the repositories and the branches of a connection, install the webhook of an app again                                                  | yes         | yes         | no                                   | no                                      |
| Add, change, connect or delete a Git provider connection, create or install a GitHub App                                                                                        | yes         | no          | no                                   | no                                      |

- An account without a proxy list sees every proxy. An admin always sees every proxy, so an admin cannot have a proxy list.
- A proxy list names existing proxies. An id of a proxy that does not exist fails with `400 unknown_scope_proxy`, so a mistyped id does not leave the account with a list that matches nothing.
- A proxy that is not in the list of an account does not exist for the account. The admin API answers `404 id_not_found`.
- An editor with a proxy list cannot save a proxy whose virtual hosts can match a host of a proxy it does not see on a shared port; such a save gets `403 forbidden`. r3v3rs3 compares the hosts that each pattern matches, so a wildcard or a regex cannot take the host of an unseen proxy by a different spelling. A pair that r3v3rs3 cannot prove disjoint counts as a conflict.
- An action that the role does not allow gets `403 forbidden`.
- A viewer gets `403 forbidden` for every admin API request other than GET before the request body is read. The exceptions are its own passkeys and API tokens and the requests that only compute a result: the proxy dry run, the gRPC reflection and health check of a proxy, the certificate coverage check and the security header analysis.
- The WebUI hides the pages that the role cannot open.
- An editor with a proxy list can select an access list for its proxies. Only an account that changes the access lists can change the content of an access list.
- When an account deletes a proxy, r3v3rs3 removes the proxy from the proxy list of each account.
- An account with a proxy list gets `403 forbidden` for every request to the deployment platform.
- The admin API never returns the value of a secret environment variable.
- An account that can change an app can take over the host through the Compose file of a [Compose app](@/reference/platform.md#compose-source), because r3v3rs3 does not restrict the settings of a Compose file. On an [agent target](@/reference/platform.md#agent-targets) this is the host of the agent.

## Rules

- A password needs at least 8 characters.
- A username has 1 to 64 characters. It cannot contain `:`, `/`, a space or a control character.
- At least one admin account remains. A change that removes the last admin gets `400 last_admin`.
- An account cannot delete itself or change its own role. The admin API answers `400 cannot_change_own_account`.
- A change of the role, the proxy list or the password ends the sessions that started before the change. This applies to the admin panel sessions and to the Admin Session sign-ins of the proxies.
- A new password deletes the passkeys of the account, also when another admin sets it. A person who added an own passkey to the account then loses the access. Add your passkeys again with the new password.
- An account that changes its own password sends the current password, and the TOTP code when TOTP is on. The same applies when an account adds or deletes a passkey. A wrong value gets `400 invalid_login_credentials` and counts as a failed sign-in, so repeated wrong values get `429 too_many_login_attempts`.
- A TOTP code works only once. If you signed in just now, wait for the next code, at most 30 seconds.
- r3v3rs3 seals the TOTP secret of an account with `r3v3rs3.key`, so a copy of `r3v3rs3.db` alone does not give the second factor. The first start of a release after 3.10.2 seals the secrets that an older release stored as plain text. When the key file does not open a secret, the account fails its TOTP step, and the secret stays in the database for the key that opens it. A release up to 3.10.2 cannot read a sealed secret, so after a downgrade an account with TOTP cannot sign in.
- A deleted account loses its sessions.

User accounts, their password hashes, passkeys, and API tokens are securely stored in the unified SQLite database (`r3v3rs3.db`). Any existing `accounts.toml` file is automatically imported into SQLite on startup and migrated.

## Create an Account

The "Accounts" page of the WebUI lists, adds, changes and deletes the accounts. Only an admin opens the page. When you add an account with TOTP, the page shows the TOTP secret once. Add it to your authenticator app at that time.

On the command line, `add-user` adds an account. Without `--role`, the account is an admin:

```bash
$ r3-server add-user alice --role editor
$ r3-server add-user bob --role viewer --totp
```

`--role` accepts `admin`, `editor` or `viewer`. The command asks for the password when `--password` is not set. An account from the command line has no proxy list. Set a proxy list on the "Accounts" page or through the admin API.

## Admin API

Only an admin account can call these endpoints.

| Endpoint                          | Action                                                                   |
|-----------------------------------|--------------------------------------------------------------------------|
| `GET /api/accounts`               | Lists the accounts with the role, the proxy list and whether TOTP is on. |
| `POST /api/accounts`              | Adds an account. The response holds `totp_secret` when TOTP is on.       |
| `PUT /api/accounts/{username}`    | Changes the role, the proxy list and, optionally, the password.          |
| `DELETE /api/accounts/{username}` | Deletes the account.                                                     |

```bash
$ curl -b cookies.txt -H 'Content-Type: application/json' \
    -d '{"username":"alice","password":"correct horse","role":"editor","proxies":["a1b2c3d"],"totp":false}' \
    http://localhost:46492/api/accounts
$ curl -b cookies.txt -X PUT -H 'Content-Type: application/json' \
    -d '{"role":"viewer"}' \
    http://localhost:46492/api/accounts/alice
```

An update without `proxies` removes the proxy list, and an update without `password` keeps the password. A new password for your own account also needs `current_password`, and `totp_code` when TOTP is on.

| Response                        | Cause                                                                                   |
|---------------------------------|-----------------------------------------------------------------------------------------|
| `400 password_too_short`        | The password has fewer than 8 characters.                                               |
| `400 invalid_username`          | The username breaks the username rules.                                                 |
| `400 invalid_account_scope`     | An admin account has a proxy list.                                                      |
| `400 invalid_login_credentials` | You change your own password, and `current_password` or `totp_code` is absent or wrong. |
| `429 too_many_login_attempts`   | `current_password` or `totp_code` was wrong too many times.                             |
| `409 account_exists`            | An account with the username exists.                                                    |
| `404 account_not_found`         | No account has the username.                                                            |

`GET /api/session` returns the username, the role and the proxy list of the signed-in account.

## WebAuthn and Passkeys

r3v3rs3 supports hardware security keys, Touch ID, Face ID, and biometric device passkeys (FIDO2 / WebAuthn, ES256 P-256) for admin authentication alongside passwords and TOTP.

### Adding a Passkey

1. Log in to the WebUI and navigate to the **Accounts** page.
2. Edit your account or click **Add Passkey** on the passkey management section.
3. Enter a descriptive label (e.g., "MacBook Touch ID" or "YubiKey 5C") and confirm the browser's biometric/security key prompt.
4. r3v3rs3 registers the public key and assigns a monotonic counter for replay protection.

Before you add or delete a passkey, fill in **Current password** in the form of your account, and **TOTP Code** when TOTP is on. A new passkey keeps your sessions, API tokens and MCP connections. A deleted passkey ends them all, because another person may hold that passkey, and the panel asks you to sign in again.

Only a signed-in session adds or deletes a passkey. An API token or an OAuth access token gets `403 forbidden`, also with the `edit` scope, because a passkey stays valid after the token is deleted.

> [!NOTE]
> WebAuthn requires a secure origin (HTTPS) or `http://localhost`. Web browsers do not permit passkeys on raw IP addresses (such as `127.0.0.1`).

### The Address of a Passkey

A passkey works at one address of the panel only: the scheme, the host and the port must all match. Another port, `http` instead of `https`, or a subdomain is another address. This stops a page on another port of the same host from using your passkey to open the panel.

| Public address (`public_url`) | Where you add a passkey                   | Where the passkey signs in             |
|-------------------------------|-------------------------------------------|----------------------------------------|
| Set                           | Only at the public address                | Only at the public address             |
| Not set                       | At the address where you opened the panel | Only at the address where you added it |

- When the address of the panel changes, sign in with your password, delete the old passkey and add a new one at the new address.
- Without a public address, a passkey of release 3.10.2 or older does not sign in, because its address was not saved. Sign in with your password, delete it and add it again. With a public address it keeps working there.
- When a reverse proxy in front of the panel sends its own name in the `Host` header, set the **Public address** on the **Settings** page to the address that you open in the browser. Without it the panel refuses a new passkey with `400 invalid_passkey`.

### Signing in with a Passkey

On the login screen, click **Sign in with Passkey**. Supported browsers will prompt for resident key authentication without needing to type the username or password. You can also sign in directly by specifying your username and confirming your passkey.

### API Endpoints

| Endpoint                        | Method | Action                                                                                                                                     |
|---------------------------------|--------|--------------------------------------------------------------------------------------------------------------------------------------------|
| `/api/auth/passkey/challenge`   | `GET`  | Obtains a single-use random challenge for WebAuthn authentication or registration.                                                         |
| `/api/auth/passkey/register`    | `POST` | Registers a newly created passkey credential for the signed-in caller. The body needs `current_password`, and `totp_code` when TOTP is on. |
| `/api/auth/passkey/{id}/delete` | `POST` | Deletes a registered passkey by its credential ID. The body needs `current_password`, and `totp_code` when TOTP is on.                     |
| `/api/login`                    | `POST` | Authenticates using `LoginMethod::Passkey` with signed WebAuthn assertion and client data.                                                 |

## API Tokens

r3v3rs3 provides persistent personal API tokens for automated scripts, CI/CD pipelines, and Prometheus scrapers so they do not need to authenticate using interactive sessions or session cookies.

### Scopes and Permissions

- **`read`**: Grants read-only access across the panel API (`Role::Viewer`). A read token cannot modify configuration, create proxies, or deploy apps. It lists the API tokens of its account, but it cannot create or delete one. The same limit applies to an OAuth access token without the `edit` scope.
- **`edit`**: Inherits the full operational permissions of the owning account (`Role::Admin` or `Role::Editor`). Accounts with `Role::Viewer` cannot create edit-scoped tokens.

### Token Security

- Each token is generated with a `r3v_` prefix followed by 32 alphanumeric random characters.
- Only the SHA-256 hash of the token is persisted in `r3v3rs3.db`. The raw secret is displayed exactly once upon generation.
- Tokens can be created or revoked at any time from the **Accounts** page in the WebUI by editing your account, or via the API endpoints below.

### Usage Example

Pass the token in the standard HTTP `Authorization` header:

```bash
$ curl -H "Authorization: Bearer r3v_a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6" \
    http://localhost:46492/api/proxies
$ curl -H "Authorization: Bearer r3v_a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6" \
    http://localhost:46492/api/metrics
```

### API Endpoints

| Endpoint                | Method   | Action                                                                  |
|-------------------------|----------|-------------------------------------------------------------------------|
| `/api/auth/tokens`      | `GET`    | Lists active API tokens for the signed-in caller's account.             |
| `/api/auth/tokens`      | `POST`   | Creates a new API token (`name`, `scope`). Returns the raw secret once. |
| `/api/auth/tokens/{id}` | `DELETE` | Revokes and deletes an API token by ID.                                 |

The [audit log](@/reference/administration.md#audit-log) records each change of an account and each sign-in.
