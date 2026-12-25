//! Databases, their tenants and replicas.

use super::*;

impl ApiClient {
    pub async fn list_dbs(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::platform::AppEntry> = self.get_json("/api/databases").await?;
        println!("{:<26} {:<20} {:<12} TARGET", "ID", "NAME", "ENGINE");
        println!("{:-<26} {:-<20} {:-<12} {:-<10}", "", "", "", "");
        for item in &entries {
            let engine = item.spec.database.as_deref().unwrap_or("-");
            println!(
                "{:<26} {:<20} {:<12} {}",
                item.id, item.name, engine, item.target
            );
        }
        Ok(())
    }

    /// A database is an app, so the app route returns it.
    pub async fn get_db(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/apps/{id}"), None)
            .await?;
        print_json(&res)
    }

    /// Creates a database. Without a version it takes the first version that the engine
    /// catalog of the server lists; the server generates the password.
    pub async fn create_db(
        &self,
        name: &str,
        engine: &str,
        version: Option<&str>,
    ) -> anyhow::Result<()> {
        let engine = engine_key(engine);
        let version = match version {
            Some(version) => version.to_string(),
            None => self.default_db_version(&engine).await?,
        };
        let req = r3v3rs3_api::platform::DatabaseRequest {
            name: name
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid db name: {e}"))?,
            engine,
            version,
            host_port: None,
            limits: Default::default(),
            project_id: None,
            environment_id: None,
        };
        let res = self
            .request(
                Method::POST,
                "/api/databases",
                Some(&serde_json::to_value(&req)?),
            )
            .await?;
        println!("database created");
        print_json(&res)
    }

    /// The first version of an engine in the engine catalog of the server.
    async fn default_db_version(&self, engine: &str) -> anyhow::Result<String> {
        let engines: Vec<r3v3rs3_api::platform::EngineInfo> =
            self.get_json("/api/databases/engines").await?;
        engines
            .into_iter()
            .find(|info| info.engine == engine)
            .and_then(|info| info.versions.into_iter().next())
            .with_context(|| format!("the server offers no database engine {engine}"))
    }

    pub async fn delete_db(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/databases/{id}"), None)
            .await?;
        println!("database/{id} deleted");
        Ok(())
    }

    pub async fn clone_db(&self, id: &str, name: &str) -> anyhow::Result<()> {
        let req = r3v3rs3_api::platform::DatabaseCloneRequest {
            name: name
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid clone name: {e}"))?,
            host_port: None,
            limits: Default::default(),
        };
        let res = self
            .request(
                Method::POST,
                &format!("/api/databases/{id}/clone"),
                Some(&serde_json::to_value(&req)?),
            )
            .await?;
        println!(
            "database/{id} clone started: its deployment restores the data and fails when the restore fails"
        );
        print_json(&res)
    }

    pub async fn replica_db(&self, id: &str, name: &str) -> anyhow::Result<()> {
        let req = r3v3rs3_api::platform::DatabaseReplicaRequest {
            name: name
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid replica name: {e}"))?,
            host_port: None,
            limits: Default::default(),
            project_id: None,
            environment_id: None,
        };
        let res = self
            .request(
                Method::POST,
                &format!("/api/databases/{id}/replicas"),
                Some(&serde_json::to_value(&req)?),
            )
            .await?;
        println!("database/{id} replica created");
        print_json(&res)
    }

    pub async fn db_logs(&self, id: &str, tail: usize) -> anyhow::Result<()> {
        let res = self
            .request(
                Method::GET,
                &format!("/api/apps/{id}/logs?tail={tail}"),
                None,
            )
            .await?;
        print_json(&res)
    }

    pub async fn db_credentials(&self, id: &str) -> anyhow::Result<()> {
        let credentials: r3v3rs3_api::platform::DatabaseCredentials = self
            .get_json(&format!("/api/databases/{id}/credentials"))
            .await?;
        println!("{:<28} {:<28} {:<34} URL", "ACCOUNT", "USER", "PASSWORD");
        for account in std::iter::once(&credentials.root).chain(&credentials.tenants) {
            let label = account.tenant.as_deref().unwrap_or("root");
            println!(
                "{:<28} {:<28} {:<34} {}",
                label, account.user, account.password, account.url
            );
        }
        Ok(())
    }

    pub async fn db_tenants(&self, id: &str) -> anyhow::Result<()> {
        let tenants: Vec<r3v3rs3_api::platform::DatabaseTenant> = self
            .get_json(&format!("/api/databases/{id}/tenants"))
            .await?;
        println!("{:<40} APPS", "TENANT");
        for tenant in &tenants {
            let apps = tenant
                .apps
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            println!("{:<40} {apps}", tenant.name);
        }
        Ok(())
    }

    pub async fn reset_db_password(&self, id: &str, tenant: Option<&str>) -> anyhow::Result<()> {
        let request = r3v3rs3_api::platform::DatabasePasswordRequest {
            tenant: tenant.map(String::from),
        };
        let reset: r3v3rs3_api::platform::DatabasePasswordReset = self
            .post_json(&format!("/api/databases/{id}/password"), &request)
            .await?;
        println!("user:     {}", reset.account.user);
        println!("password: {}", reset.account.password);
        println!("url:      {}", reset.account.url);
        for app in &reset.redeployed {
            println!("redeployed: {app}");
        }
        for app in &reset.failed {
            eprintln!("not redeployed, keeps the old password until its next deployment: {app}");
        }
        Ok(())
    }

    pub async fn delete_db_tenant(&self, id: &str, tenant: &str) -> anyhow::Result<()> {
        self.request(
            Method::DELETE,
            &format!("/api/databases/{id}/tenants/{tenant}"),
            None,
        )
        .await?;
        println!("database/{id} tenant {tenant} deleted");
        Ok(())
    }
}

/// The catalog key of an engine, accepting the common long names.
pub(super) fn engine_key(engine: &str) -> String {
    match engine.to_ascii_lowercase().as_str() {
        "postgresql" => "postgres".to_string(),
        "mongo" => "mongodb".to_string(),
        other => other.to_string(),
    }
}
