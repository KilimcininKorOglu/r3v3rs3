//! Git connections, repositories and branches.

use super::*;

fn parse_git_provider(
    provider_str: &str,
) -> anyhow::Result<r3v3rs3_api::git_connection::GitProvider> {
    match provider_str.to_ascii_lowercase().as_str() {
        "github" => Ok(r3v3rs3_api::git_connection::GitProvider::Github),
        "gitlab" => Ok(r3v3rs3_api::git_connection::GitProvider::Gitlab),
        "gitea" => Ok(r3v3rs3_api::git_connection::GitProvider::Gitea),
        other => anyhow::bail!("unknown provider: {other}. Expected github, gitlab, or gitea"),
    }
}

fn parse_git_url(
    url: Option<String>,
) -> anyhow::Result<Option<r3v3rs3_api::git_connection::ProviderUrl>> {
    match url {
        Some(u) => Ok(Some(
            u.parse().map_err(|e| anyhow::anyhow!("invalid url: {e}"))?,
        )),
        None => Ok(None),
    }
}

fn parse_git_name(name: Option<String>) -> anyhow::Result<r3v3rs3_api::container::AppName> {
    name.ok_or_else(|| anyhow::anyhow!("--name is required when payload is omitted"))?
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid name: {e}"))
}

pub(super) fn build_git_connection_payload(
    name: Option<String>,
    provider: Option<String>,
    url: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    payload: Option<String>,
) -> anyhow::Result<r3v3rs3_api::git_connection::GitConnectionRequest> {
    if let Some(p) = payload {
        return load_typed_payload(&p);
    }
    let n = parse_git_name(name)?;
    let p_str = provider
        .ok_or_else(|| anyhow::anyhow!("--provider is required when payload is omitted"))?;
    let p = parse_git_provider(&p_str)?;
    let cid = client_id
        .ok_or_else(|| anyhow::anyhow!("--client-id is required when payload is omitted"))?;
    let parsed_url = parse_git_url(url)?;

    Ok(r3v3rs3_api::git_connection::GitConnectionRequest {
        name: n,
        provider: p,
        url: parsed_url,
        client_id: cid,
        client_secret,
    })
}

impl ApiClient {
    pub async fn list_git_connections(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::git_connection::GitConnectionEntry> =
            self.get_json("/api/git/connections").await?;
        println!(
            "{:<26} {:<20} {:<12} {:<14} ACCOUNT",
            "ID", "NAME", "PROVIDER", "STATUS"
        );
        println!(
            "{:-<26} {:-<20} {:-<12} {:-<14} {:-<20}",
            "", "", "", "", ""
        );
        for item in &entries {
            let status = match item.status {
                r3v3rs3_api::git_connection::ConnectionStatus::NotConnected => "not_connected",
                r3v3rs3_api::git_connection::ConnectionStatus::Connected => "connected",
                r3v3rs3_api::git_connection::ConnectionStatus::Expired => "expired",
            };
            let account = item.account.as_deref().unwrap_or("-");
            println!(
                "{:<26} {:<20} {:<12} {:<14} {}",
                item.id,
                item.name,
                item.provider.as_str(),
                status,
                account
            );
        }
        Ok(())
    }

    pub async fn get_git_connection(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/git/connections/{id}"), None)
            .await?;
        print_json(&res)
    }

    pub async fn add_git_connection(
        &self,
        name: Option<String>,
        provider: Option<String>,
        url: Option<String>,
        client_id: Option<String>,
        client_secret: Option<String>,
        payload: Option<String>,
    ) -> anyhow::Result<()> {
        let val =
            build_git_connection_payload(name, provider, url, client_id, client_secret, payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/git/connections",
                Some(&serde_json::to_value(&val)?),
            )
            .await?;
        println!("git connection added");
        print_json(&res)
    }

    pub async fn delete_git_connection(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/git/connections/{id}"), None)
            .await?;
        println!("git connection/{id} deleted");
        Ok(())
    }

    pub async fn list_git_repos(
        &self,
        id: &str,
        search: Option<&str>,
        page: Option<u32>,
    ) -> anyhow::Result<()> {
        let mut path = format!("/api/git/connections/{id}/repositories?");
        if let Some(s) = search {
            path.push_str(&format!("search={s}&"));
        }
        if let Some(p) = page {
            path.push_str(&format!("page={p}&"));
        }
        let res = self.request(Method::GET, &path, None).await?;
        if let Some(arr) = res.as_array() {
            println!("{:<40} {:<10} CLONE_URL", "REPOSITORY", "PRIVATE");
            println!("{:-<40} {:-<10} {:-<40}", "", "", "");
            for item in arr {
                let full_name = item
                    .get("full_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("-");
                let private = item
                    .get("private")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let clone_url = item
                    .get("clone_url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("-");
                println!("{:<40} {:<10} {}", full_name, private, clone_url);
            }
        } else {
            print_json(&res)?;
        }
        Ok(())
    }

    pub async fn list_git_branches(&self, id: &str, repo: &str) -> anyhow::Result<()> {
        let path = format!("/api/git/connections/{id}/branches?repository={repo}");
        let res = self.request(Method::GET, &path, None).await?;
        if let Some(arr) = res.as_array() {
            println!("BRANCH");
            println!("{:-<30}", "");
            for item in arr {
                let b = item.as_str().unwrap_or("-");
                println!("{}", b);
            }
        } else {
            print_json(&res)?;
        }
        Ok(())
    }
}
