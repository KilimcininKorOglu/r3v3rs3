//! Applications, their environment values and deploy hooks.

use super::*;

impl ApiClient {
    /// Reads the Git token from standard input, so it never appears in the process list,
    /// and stores it for the app. The answer holds no token.
    pub async fn set_app_git_token(&self, id: &str) -> anyhow::Result<()> {
        let mut token = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut token)?;
        let token = token.trim();
        anyhow::ensure!(!token.is_empty(), "no Git token on standard input");
        let body = serde_json::json!({ "token": token });
        let app = self
            .request(
                Method::PUT,
                &format!("/api/apps/{id}/git_token"),
                Some(&body),
            )
            .await?;
        print_json(&app)
    }

    pub async fn list_apps(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::platform::AppEntry> = self.get_json("/api/apps").await?;
        println!(
            "{:<26} {:<20} {:<14} {:<8} DOMAINS",
            "ID", "NAME", "TARGET", "DEPLOY"
        );
        println!("{:-<26} {:-<20} {:-<14} {:-<8} {:-<20}", "", "", "", "", "");
        for item in &entries {
            let domains = item
                .spec
                .domains
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let deploy = if item.deploy_needed { "needed" } else { "-" };
            println!(
                "{:<26} {:<20} {:<14} {:<8} {}",
                item.id, item.name, item.target, deploy, domains
            );
        }
        Ok(())
    }

    pub async fn get_app(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/apps/{id}"), None)
            .await?;
        print_json(&res)
    }

    pub async fn deploy_app(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::POST, &format!("/api/apps/{id}/deploy"), None)
            .await?;
        println!("app/{id} deployment triggered");
        Ok(())
    }

    pub async fn cancel_deployment(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, &format!("/api/deployments/{id}/cancel"), None)
            .await?;
        print_json(&res)
    }

    pub async fn rollback_app(&self, id: &str) -> anyhow::Result<()> {
        let dep_id = self.resolve_rollback_deployment_id(id).await?;
        self.request(
            Method::POST,
            &format!("/api/deployments/{dep_id}/rollback"),
            None,
        )
        .await?;
        println!("deployment/{dep_id} rollback queued");
        Ok(())
    }

    async fn resolve_rollback_deployment_id(&self, id: &str) -> anyhow::Result<String> {
        let deployments_url = format!("/api/apps/{id}/deployments");
        if let Ok(res) = self.request(Method::GET, &deployments_url, None).await {
            let target = res
                .as_array()
                .and_then(|arr| arr.get(1))
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_str());
            if let Some(target_dep) = target {
                return Ok(target_dep.to_string());
            }
        }
        Ok(id.to_string())
    }

    pub async fn start_app(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::POST, &format!("/api/apps/{id}/start"), None)
            .await?;
        println!("app/{id} started");
        Ok(())
    }

    pub async fn stop_app(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::POST, &format!("/api/apps/{id}/stop"), None)
            .await?;
        println!("app/{id} stopped");
        Ok(())
    }

    pub async fn restart_app(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::POST, &format!("/api/apps/{id}/restart"), None)
            .await?;
        println!("app/{id} restarted");
        Ok(())
    }

    pub async fn delete_app(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/apps/{id}"), None)
            .await?;
        println!("app/{id} deleted");
        Ok(())
    }

    pub async fn add_app(&self, payload: &str) -> anyhow::Result<()> {
        let req: r3v3rs3_api::platform::AppRequest = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/apps",
                Some(&serde_json::to_value(&req)?),
            )
            .await?;
        println!("app created");
        print_json(&res)
    }

    pub async fn update_app(&self, id: &str, payload: &str) -> anyhow::Result<()> {
        let req: r3v3rs3_api::platform::AppRequest = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::PUT,
                &format!("/api/apps/{id}"),
                Some(&serde_json::to_value(&req)?),
            )
            .await?;
        println!("app/{id} updated");
        print_json(&res)
    }

    pub async fn app_logs(&self, id: &str, tail: usize) -> anyhow::Result<()> {
        let res = self
            .request(
                Method::GET,
                &format!("/api/apps/{id}/logs?tail={tail}"),
                None,
            )
            .await?;
        if let Some(arr) = res.as_array() {
            for line in arr {
                if let Some(text) = line.get("message").and_then(|m| m.as_str()) {
                    println!("{}", text);
                } else if let Some(text) = line.as_str() {
                    println!("{}", text);
                }
            }
        } else if let Some(text) = res.as_str() {
            println!("{}", text);
        } else {
            print_json(&res)?;
        }
        Ok(())
    }

    pub async fn app_dashboard(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/apps/{id}/dashboard"), None)
            .await?;
        print_json(&res)
    }

    pub async fn app_diagnostics(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/apps/{id}/diagnostics"), None)
            .await?;
        print_json(&res)
    }

    pub async fn app_log_size(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/apps/{id}/logs/size"), None)
            .await?;
        print_json(&res)
    }

    pub async fn vacuum_app_logs(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, &format!("/api/apps/{id}/logs/vacuum"), None)
            .await?;
        println!("app/{id} container logs vacuumed");
        print_json(&res)
    }

    pub async fn get_app_env(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/apps/{id}/env"), None)
            .await?;
        print_json(&res)
    }

    pub async fn set_app_env(&self, id: &str, pairs: &[String]) -> anyhow::Result<()> {
        let mut entries = Vec::with_capacity(pairs.len());
        for pair in pairs {
            if let Some((k, v)) = pair.split_once('=') {
                let key: r3v3rs3_api::container::EnvKey = k
                    .parse()
                    .map_err(|e| anyhow::anyhow!("invalid env key '{k}': {e}"))?;
                let is_secret = is_likely_secret_key(k);
                entries.push(r3v3rs3_api::platform::EnvEntry {
                    key,
                    value: Some(v.to_string()),
                    secret: is_secret,
                });
            } else {
                bail!("invalid env pair '{pair}', expected KEY=VALUE format");
            }
        }
        self.request(
            Method::PUT,
            &format!("/api/apps/{id}/env"),
            Some(&serde_json::to_value(&entries)?),
        )
        .await?;
        println!("app/{id} environment variables updated; the next deployment uses them");
        Ok(())
    }

    pub async fn generate_app_env(
        &self,
        id: &str,
        save: bool,
        overwrite: bool,
    ) -> anyhow::Result<()> {
        let body = r3v3rs3_api::compose_env::GenerateAppEnvSecretsRequest { save, overwrite };
        let res = self
            .request(
                Method::POST,
                &format!("/api/apps/{id}/env/generate"),
                Some(&serde_json::to_value(&body)?),
            )
            .await?;
        print_json(&res)
    }

    pub async fn resolve_env_template(
        &self,
        template: Option<&str>,
        file: Option<&std::path::Path>,
        overwrite: bool,
    ) -> anyhow::Result<()> {
        let template_content = if let Some(path) = file {
            Some(std::fs::read_to_string(path)?)
        } else {
            template.map(|t| t.to_string())
        };
        let body = r3v3rs3_api::compose_env::ResolveEnvTemplateRequest {
            template: template_content,
            entries: None,
            overwrite,
        };
        let res = self
            .request(
                Method::POST,
                "/api/compose/env/generate",
                Some(&serde_json::to_value(&body)?),
            )
            .await?;
        print_json(&res)
    }
}

fn is_likely_secret_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.ends_with("_PASSWORD")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_KEY")
        || upper.ends_with("_TOKEN")
        || upper.contains("PASSWORD")
        || upper.contains("SECRET")
}

impl ApiClient {
    /// Replaces the deploy hooks of an app (`PUT /api/apps/{id}/hooks`); a hook left out is
    /// removed.
    pub async fn update_app_hooks(
        &self,
        id: &str,
        pre_deploy: Option<String>,
        post_deploy: Option<String>,
    ) -> anyhow::Result<()> {
        let hooks = r3v3rs3_api::platform::DeploymentLifecycleHooks {
            pre_deploy,
            post_deploy,
        };
        let _app: r3v3rs3_api::platform::AppEntry = self
            .put_json(&format!("/api/apps/{id}/hooks"), &hooks)
            .await?;
        println!("app/{id} deploy hooks updated");
        Ok(())
    }
}
