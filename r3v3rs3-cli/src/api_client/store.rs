//! The app store.

use super::*;

fn resolve_store_source(
    store_app: &r3v3rs3_api::store::StoreApp,
) -> anyhow::Result<r3v3rs3_api::platform::AppSource> {
    if let Some(ref image) = store_app.image {
        return Ok(r3v3rs3_api::platform::AppSource::Image {
            image: image
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid image: {e}"))?,
        });
    }
    if let Some(ref repo) = store_app.repository {
        let service_str = store_app.service.as_deref().unwrap_or("web");
        return Ok(r3v3rs3_api::platform::AppSource::Compose {
            repository: Some(
                repo.parse()
                    .map_err(|e| anyhow::anyhow!("invalid repository URL: {e}"))?,
            ),
            branch: store_app
                .branch
                .as_deref()
                .unwrap_or("main")
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid branch: {e}"))?,
            file: store_app.file.as_deref().and_then(|f| f.parse().ok()),
            service: service_str
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid service: {e}"))?,
            connection: None,
            compose_yaml: None,
        });
    }
    anyhow::bail!(
        "store app '{}' has neither image nor repository",
        store_app.id
    )
}

fn build_store_spec(
    store_app: r3v3rs3_api::store::StoreApp,
    domains: Vec<r3v3rs3_api::subject_name::SubjectName>,
) -> anyhow::Result<r3v3rs3_api::platform::AppSpec> {
    let source = resolve_store_source(&store_app)?;
    Ok(r3v3rs3_api::platform::AppSpec {
        source,
        port: store_app.port,
        domains,
        canonical_domain: None,
        ports: Vec::new(),
        health_check_path: store_app.health_check_path,
        volumes: Vec::new(),
        restart: Default::default(),
        limits: Default::default(),
        host_port: None,
        database: None,
        uses_database: None,
        replica_of: None,
        auto_deploy: false,
        require_approval: false,
        deploy_window: None,
        tag_trigger: None,
        watch_paths: Vec::new(),
        host_ports: Vec::new(),
        store_app_id: Some(store_app.id),
        targets: Vec::new(),
        load_balancing: None,
        alert_rules: None,
        sticky: None,
        git_config: None,
        env_groups: Vec::new(),
        preview: None,
        preview_of: None,
        buildkit: None,
        bot_blocker: false,
        grpc_web: false,
        frame_protection: true,
        compression: true,
        project_id: None,
        environment_id: None,
        lifecycle_hooks: None,
        request_timeout: None,
    })
}

impl ApiClient {
    pub async fn list_store(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::store::StoreApp> = self.get_json("/api/store").await?;
        println!("{:<24} {:<24} {:<16} TYPE", "ID", "NAME", "CATEGORY");
        println!("{:-<24} {:-<24} {:-<16} {:-<10}", "", "", "", "");
        for item in &entries {
            let cat = item.category.as_deref().unwrap_or("-");
            let typ = if item.file.is_some() || item.repository.is_some() {
                "compose"
            } else {
                "image"
            };
            println!("{:<24} {:<24} {:<16} {}", item.id, item.name, cat, typ);
        }
        Ok(())
    }

    pub async fn refresh_store(&self) -> anyhow::Result<()> {
        self.request(Method::POST, "/api/store/refresh", None)
            .await?;
        println!("app store catalog refreshed");
        Ok(())
    }

    pub async fn install_store(
        &self,
        app_id: &str,
        name: &str,
        domain: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut domains = Vec::new();
        if let Some(d) = domain {
            domains.push(
                d.parse()
                    .map_err(|e| anyhow::anyhow!("invalid domain: {e}"))?,
            );
        }
        let catalog: r3v3rs3_api::store::StoreCatalog = self.get_json("/api/store").await?;
        let store_app = catalog
            .apps
            .into_iter()
            .find(|a| a.id == app_id)
            .ok_or_else(|| anyhow::anyhow!("app '{app_id}' not found in store catalog"))?;

        let spec = build_store_spec(store_app, domains)?;
        let req = r3v3rs3_api::platform::AppRequest {
            name: name
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid app name: {e}"))?,
            target: "local"
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid target id: {e}"))?,
            spec,
        };

        let res: r3v3rs3_api::platform::AppEntry = self.post_json("/api/apps", &req).await?;
        println!(
            "app store application '{app_id}' installed as '{name}' (id: {})",
            res.id
        );
        Ok(())
    }
}
