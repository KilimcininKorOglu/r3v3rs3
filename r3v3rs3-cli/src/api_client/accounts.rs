//! Accounts and API tokens.

use super::*;

pub(super) fn build_account_create_payload(
    username: Option<String>,
    password: Option<String>,
    role: &str,
    payload: Option<String>,
) -> anyhow::Result<r3v3rs3_api::auth::NewAccount> {
    if let Some(p) = payload {
        load_typed_payload(&p)
    } else {
        let u = username
            .ok_or_else(|| anyhow::anyhow!("--username is required when payload is omitted"))?;
        let p = password
            .ok_or_else(|| anyhow::anyhow!("--password is required when payload is omitted"))?;
        let r = match role.to_ascii_lowercase().as_str() {
            "admin" => r3v3rs3_api::auth::Role::Admin,
            "editor" => r3v3rs3_api::auth::Role::Editor,
            "viewer" => r3v3rs3_api::auth::Role::Viewer,
            other => anyhow::bail!("unknown role: {other}. Expected admin, editor, or viewer"),
        };
        Ok(r3v3rs3_api::auth::NewAccount {
            username: u,
            password: p,
            role: r,
            proxies: None,
            totp: false,
        })
    }
}

/// The path of an account. A username can hold `?`, `#` and `%`.
pub(super) fn account_path(username: &str) -> String {
    format!("/api/accounts/{}", r3v3rs3_api::percent::encode(username))
}

/// The API replaces the role and the proxy list, so the update repeats the current values that the
/// command does not name. An admin has no proxy list.
pub(super) fn build_account_update(
    current: r3v3rs3_api::auth::AccountInfo,
    password: Option<String>,
    role: Option<String>,
    confirmation: r3v3rs3_api::auth::Reauthentication,
) -> anyhow::Result<r3v3rs3_api::auth::AccountUpdate> {
    let role = match role.as_deref() {
        Some("admin") => r3v3rs3_api::auth::Role::Admin,
        Some("editor") => r3v3rs3_api::auth::Role::Editor,
        Some("viewer") => r3v3rs3_api::auth::Role::Viewer,
        Some(other) => anyhow::bail!("unknown role: {other}. Expected admin, editor, or viewer"),
        None => current.role,
    };
    Ok(r3v3rs3_api::auth::AccountUpdate {
        password,
        role,
        proxies: current.proxies.filter(|_| !role.is_admin()),
        confirmation,
    })
}

pub(super) fn build_token_create_payload(
    name: Option<String>,
    scope: &str,
    payload: Option<String>,
) -> anyhow::Result<r3v3rs3_api::auth::CreateApiTokenRequest> {
    if let Some(p) = payload {
        load_typed_payload(&p)
    } else {
        let n =
            name.ok_or_else(|| anyhow::anyhow!("--name is required when payload is omitted"))?;
        let sc = match scope.to_ascii_lowercase().as_str() {
            "read" => r3v3rs3_api::auth::TokenScope::Read,
            "edit" | "write" => r3v3rs3_api::auth::TokenScope::Edit,
            other => anyhow::bail!("unknown scope: {other}. Expected 'read' or 'edit'"),
        };
        Ok(r3v3rs3_api::auth::CreateApiTokenRequest { name: n, scope: sc })
    }
}

impl ApiClient {
    pub async fn list_accounts(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::auth::AccountInfo> = self.get_json("/api/accounts").await?;
        println!("{:<24} {:<12} PROXIES", "USERNAME", "ROLE");
        println!("{:-<24} {:-<12} {:-<20}", "", "", "");
        for item in &entries {
            let role = match item.role {
                r3v3rs3_api::auth::Role::Admin => "admin",
                r3v3rs3_api::auth::Role::Editor => "editor",
                r3v3rs3_api::auth::Role::Viewer => "viewer",
            };
            let proxies = item
                .proxies
                .as_ref()
                .map(|s| format!("{} proxies", s.len()))
                .unwrap_or_else(|| "all".to_string());
            println!("{:<24} {:<12} {}", item.username, role, proxies);
        }
        Ok(())
    }

    pub async fn create_account(
        &self,
        username: Option<String>,
        password: Option<String>,
        role: &str,
        payload: Option<String>,
    ) -> anyhow::Result<()> {
        let val = build_account_create_payload(username, password, role, payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/accounts",
                Some(&serde_json::to_value(&val)?),
            )
            .await?;
        println!("account created");
        print_json(&res)
    }

    async fn account(&self, username: &str) -> anyhow::Result<r3v3rs3_api::auth::AccountInfo> {
        let accounts: Vec<r3v3rs3_api::auth::AccountInfo> = self.get_json("/api/accounts").await?;
        accounts
            .into_iter()
            .find(|account| account.username == username)
            .with_context(|| format!("account '{username}' not found"))
    }

    pub async fn update_account(
        &self,
        username: &str,
        password: Option<String>,
        role: Option<String>,
        confirmation: r3v3rs3_api::auth::Reauthentication,
        payload: Option<String>,
    ) -> anyhow::Result<()> {
        let val = match payload {
            Some(payload) => load_typed_payload(&payload)?,
            None => {
                let current = self.account(username).await?;
                build_account_update(current, password, role, confirmation)?
            }
        };
        let res = self
            .request(
                Method::PUT,
                &account_path(username),
                Some(&serde_json::to_value(&val)?),
            )
            .await?;
        println!("account/{username} updated");
        print_json(&res)
    }

    pub async fn delete_account(&self, username: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &account_path(username), None)
            .await?;
        println!("account/{username} deleted");
        Ok(())
    }

    pub async fn list_tokens(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::auth::ApiTokenInfo> =
            self.get_json("/api/auth/tokens").await?;
        println!("{:<26} {:<24} SCOPE", "ID", "NAME");
        println!("{:-<26} {:-<24} {:-<10}", "", "", "");
        for item in &entries {
            let scope = match item.scope {
                r3v3rs3_api::auth::TokenScope::Read => "read",
                r3v3rs3_api::auth::TokenScope::Edit => "edit",
            };
            println!("{:<26} {:<24} {}", item.id, item.name, scope);
        }
        Ok(())
    }

    pub async fn create_token(
        &self,
        name: Option<String>,
        scope: &str,
        payload: Option<String>,
    ) -> anyhow::Result<()> {
        let val = build_token_create_payload(name, scope, payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/auth/tokens",
                Some(&serde_json::to_value(&val)?),
            )
            .await?;
        println!("token created");
        print_json(&res)
    }

    pub async fn delete_token(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/auth/tokens/{id}"), None)
            .await?;
        println!("token/{id} deleted");
        Ok(())
    }
}
