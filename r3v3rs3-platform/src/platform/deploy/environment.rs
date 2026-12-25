//! The environment values and database connections of a container.

use super::container::ensure_database_running;
use super::*;

impl Platform {
    pub(super) async fn effective_env(&self, job: &Job) -> anyhow::Result<Vec<EnvVar>> {
        self.effective_env_for(job.app, job.deployment, &job.spec, &job.env)
            .await
    }

    async fn resolve_environment_vars(&self, spec: &AppSpec) -> anyhow::Result<Vec<EnvVar>> {
        let Some(env_id) = spec.environment_id else {
            return Ok(Vec::new());
        };
        if let Some(env) = self.store.environment(env_id).await? {
            if Some(env.project_id) != spec.project_id {
                bail!("environment does not match app project");
            }
        } else {
            bail!("environment not found");
        }
        let env_stored = self.store.environment_vars(env_id).await?;
        self.open_env(env_id, &env_stored)
    }

    pub(super) async fn effective_env_for(
        &self,
        app: ShortId,
        deployment: ShortId,
        spec: &AppSpec,
        stored_env: &[StoredEnv],
    ) -> anyhow::Result<Vec<EnvVar>> {
        let mut vars = if let Some(config) = &spec.git_config {
            self.fetch_git_config_env(app, deployment, spec, config)
                .await?
        } else {
            Vec::new()
        };
        for &group_id in &spec.env_groups {
            let group_stored = self.store.env_group_vars(group_id).await?;
            let group_vars = self.open_env(group_id, &group_stored)?;
            merge_env_vars(&mut vars, group_vars);
        }
        let env_vars = self.resolve_environment_vars(spec).await?;
        merge_env_vars(&mut vars, env_vars);
        let panel_env = self.open_env(app, stored_env)?;
        merge_env_vars(&mut vars, panel_env);
        Ok(vars)
    }

    async fn fetch_git_config_env(
        &self,
        app: ShortId,
        deployment: ShortId,
        spec: &AppSpec,
        config: &r3v3rs3_api::platform::GitConfigFile,
    ) -> anyhow::Result<Vec<EnvVar>> {
        let (repo, default_branch, connection) = match &config.repository {
            Some(repo) => (
                repo.clone(),
                config.branch.clone().unwrap_or_else(GitRef::main),
                None,
            ),
            None => match &spec.source {
                AppSource::Git {
                    repository,
                    branch,
                    connection,
                    ..
                } => (repository.clone(), branch.clone(), *connection),
                AppSource::Compose {
                    repository: Some(repository),
                    branch,
                    connection,
                    ..
                } => (repository.clone(), branch.clone(), *connection),
                AppSource::Compose {
                    repository: None, ..
                }
                | AppSource::Image { .. } => {
                    bail!("git_config requires repository for image or inline compose apps");
                }
            },
        };
        let branch = config.branch.as_ref().unwrap_or(&default_branch);
        let checkout_dir = self.build_dir.join(format!("git-env-{deployment}"));
        let credential = self.git_credential(app, connection).await?;
        let content = self
            .fetch_file(
                &repo,
                branch,
                credential.as_ref(),
                &config.path,
                &checkout_dir,
            )
            .await;
        if let Err(err) = remove_dir(&checkout_dir).await {
            error!(dir = %checkout_dir.display(), "failed to remove a configuration checkout: {err}");
        }
        let parsed = r3v3rs3_api::platform::parse_env_file(&content?);
        let vars = parsed
            .into_iter()
            .map(|(key, value)| EnvVar { key, value })
            .collect();
        Ok(vars)
    }

    /// Checks out `branch` into `dir` and reads the text file `path` of it.
    async fn fetch_file(
        &self,
        repo: &RepoUrl,
        branch: &GitRef,
        credential: Option<&GitCredential>,
        path: &RelPath,
        dir: &Path,
    ) -> anyhow::Result<String> {
        tokio::fs::create_dir_all(dir).await?;
        self.fetcher
            .fetch(repo, Revision::Branch(branch), credential, dir)
            .await?;
        read_text(&real_file(dir, path)?)
            .await
            .with_context(|| format!("failed to read git config file: {path}"))
    }

    pub(super) fn open_env(&self, app: ShortId, env: &[StoredEnv]) -> anyhow::Result<Vec<EnvVar>> {
        env.iter()
            .map(|var| {
                Ok(EnvVar {
                    key: var.key.parse()?,
                    value: self.open_value(app, var)?,
                })
            })
            .collect()
    }
}

pub(super) fn merge_env_vars(target: &mut Vec<EnvVar>, new_vars: Vec<EnvVar>) {
    for var in new_vars {
        if let Some(existing) = target.iter_mut().find(|v| v.key == var.key) {
            existing.value = var.value;
        } else {
            target.push(var);
        }
    }
}

impl Platform {
    /// The connection of the database that the app uses, as the environment of the container.
    /// The app and the database are on the shared network, so the app reaches the database and
    /// its replicas by their host names and container ports.
    pub(super) async fn database_env(
        &self,
        user: &DatabaseUser<'_>,
        runtime: &dyn ContainerRuntime,
    ) -> anyhow::Result<Vec<EnvVar>> {
        let Some(db_id) = user.spec.uses_database else {
            return Ok(Vec::new());
        };
        let db = self.app(db_id).await?;
        let Some(engine) = db.spec.database.clone() else {
            bail!("the app {} is not a database", db.name);
        };
        let info = r3v3rs3_api::platform::engine_info(&engine)
            .ok_or_else(|| anyhow!("the engine {} is not in the database catalog", engine))?;
        if db.target != user.target {
            bail!(
                "the database {} runs on another target than the app",
                db.name
            );
        }
        ensure_database_running(runtime, db_id, &db.name).await?;
        let credentials = self.database_credentials(&db, user, &info).await?;
        let replicas = self.running_replicas(db_id, runtime).await;
        let primary = (app_host(db_id), db.spec.port);
        connection_env(connection_values(&info, &primary, &credentials, &replicas))
    }

    /// The account that the app connects with: its tenant on a shared server, or the root
    /// account of a database of its own project environment.
    async fn database_credentials(
        &self,
        db: &AppEntry,
        user: &DatabaseUser<'_>,
        info: &r3v3rs3_api::platform::EngineInfo,
    ) -> anyhow::Result<super::super::tenant::Credentials> {
        if super::super::tenant::is_shared(db) {
            let (project, environment) = (user.spec.project_id, user.spec.environment_id);
            let tenant = super::super::tenant::tenant_name(user.app, project, environment);
            return self.ensure_tenant(db.id, &tenant).await;
        }
        Self::check_database_scope(db, user)?;
        let password = self.open_password(db.id, info).await?;
        Ok(super::super::tenant::Credentials::root(info, password))
    }

    fn check_database_scope(db: &AppEntry, user: &DatabaseUser<'_>) -> anyhow::Result<()> {
        if db.spec.project_id != user.spec.project_id
            || db.spec.environment_id != user.spec.environment_id
        {
            bail!(
                "the database {} belongs to a different project or environment",
                db.name
            );
        }
        Ok(())
    }

    /// Opens the password of the database, which its creation stored as a secret variable.
    pub async fn open_password(
        &self,
        db_id: ShortId,
        info: &r3v3rs3_api::platform::EngineInfo,
    ) -> anyhow::Result<String> {
        let stored = self.store.env(db_id).await?;
        match stored
            .iter()
            .find(|var| var.key.as_str() == info.password_env)
        {
            Some(var) => self.open_value(db_id, var),
            None => Ok(String::new()),
        }
    }

    /// The running read replicas of the database, with the container port of each.
    async fn running_replicas(
        &self,
        db_id: ShortId,
        runtime: &dyn ContainerRuntime,
    ) -> Vec<(ShortId, u16)> {
        let Ok(apps) = self.store.apps().await else {
            return Vec::new();
        };
        let mut replicas = Vec::new();
        for app in apps {
            if app.spec.replica_of == Some(db_id)
                && ensure_database_running(runtime, app.id, &app.name)
                    .await
                    .is_ok()
            {
                replicas.push((app.id, app.spec.port));
            }
        }
        replicas
    }
}

/// The connection values as container environment variables.
fn connection_env(values: Vec<(String, String)>) -> anyhow::Result<Vec<EnvVar>> {
    let mut env = Vec::with_capacity(values.len());
    for (key, value) in values {
        env.push(EnvVar {
            key: key.parse()?,
            value,
        });
    }
    Ok(env)
}

/// The start command of a Redis container. Redis keeps its users in the ACL file of its data
/// volume, so the tenants and a new root password survive a restart of the container. A
/// server that loads an ACL file ignores `--requirepass` and opens its default user without a
/// password, so the first start writes the default user from `REDIS_PASSWORD` (its SHA-256
/// hash) into the file; later starts keep the user of the file, like the other engines keep
/// their root password in their data. A Redis without the variable starts without a password,
/// as before. The entrypoint runs the server as the `redis` user, which must own the file.
const REDIS_START: &str = "f=/data/users.acl; touch \"$f\" && \
if ! grep -q '^user default ' \"$f\"; then \
if [ -n \"$REDIS_PASSWORD\" ]; then \
echo \"user default on #$(printf %s \"$REDIS_PASSWORD\" | sha256sum | cut -d' ' -f1) ~* &* +@all\"; \
else echo 'user default on nopass ~* &* +@all'; fi >> \"$f\"; fi && \
chown redis:redis \"$f\" && exec docker-entrypoint.sh redis-server --aclfile \"$f\"";

/// The start command of a database container. Redis reads its password in the shell, so the
/// container spec never holds it. PostgreSQL archives its WAL when `archive` is set: the
/// archive volume belongs to root when Docker creates it, so the shell gives it to the
/// `postgres` user before the entrypoint drops its rights.
pub fn database_command(engine: Option<&str>, archive: bool) -> Option<Vec<String>> {
    let script = match engine {
        Some("redis") if archive => super::super::aof::AOF_START,
        Some("redis") => REDIS_START,
        Some("postgres") if archive => super::super::wal::POSTGRES_ARCHIVE_START,
        Some("mysql" | "mariadb") if archive => return Some(super::super::binlog::binlog_command()),
        Some("mongodb") if archive => super::super::mongo::MONGO_REPLICA_START,
        _ => return None,
    };
    Some(vec!["sh".to_string(), "-c".to_string(), script.to_string()])
}

/// The environment entries of a database connection: the variables of the engine,
/// DATABASE_URL, and read replica URLs, for the host name and the container port of the
/// database on its network.
fn connection_values(
    info: &r3v3rs3_api::platform::EngineInfo,
    (host, port): &(String, u16),
    credentials: &super::super::tenant::Credentials,
    replicas: &[(ShortId, u16)],
) -> Vec<(String, String)> {
    let mut values = vec![
        (format!("{}_HOST", info.env_prefix), host.clone()),
        (format!("{}_PORT", info.env_prefix), port.to_string()),
        (
            format!("{}_USER", info.env_prefix),
            credentials.user.clone(),
        ),
        (
            format!("{}_PASSWORD", info.env_prefix),
            credentials.password.clone(),
        ),
    ];
    if !credentials.database.is_empty() {
        values.push((
            format!("{}_DATABASE", info.env_prefix),
            credentials.database.clone(),
        ));
    }
    if let Some(prefix) = &credentials.key_prefix {
        values.push((format!("{}_PREFIX", info.env_prefix), prefix.clone()));
    }
    let url = format_url(info, host, *port, credentials);
    values.push(("DATABASE_URL".to_string(), url));
    values.extend(replica_values(info, credentials, replicas));
    values
}

/// The read replica entries of a database connection: the first replica as the read
/// address, and every replica in `DATABASE_READ_URLS`.
fn replica_values(
    info: &r3v3rs3_api::platform::EngineInfo,
    credentials: &super::super::tenant::Credentials,
    replicas: &[(ShortId, u16)],
) -> Vec<(String, String)> {
    let Some(&(first, read_port)) = replicas.first() else {
        return Vec::new();
    };
    let read_host = app_host(first);
    let read_url = format_url(info, &read_host, read_port, credentials);
    let all_urls = replicas
        .iter()
        .map(|&(replica, port)| format_url(info, &app_host(replica), port, credentials))
        .collect::<Vec<_>>()
        .join(",");
    vec![
        ("DATABASE_READ_URL".to_string(), read_url.clone()),
        ("DATABASE_REPLICA_URL".to_string(), read_url),
        (format!("{}_READ_HOST", info.env_prefix), read_host),
        (
            format!("{}_READ_PORT", info.env_prefix),
            read_port.to_string(),
        ),
        ("DATABASE_READ_URLS".to_string(), all_urls),
    ]
}

pub(crate) fn format_url(
    info: &r3v3rs3_api::platform::EngineInfo,
    host: &str,
    port: u16,
    credentials: &super::super::tenant::Credentials,
) -> String {
    let super::super::tenant::Credentials {
        user,
        password,
        database,
        database_in_url,
        ..
    } = credentials;
    let url = match (user.is_empty(), *database_in_url) {
        (true, _) => format!("{}://{host}:{port}", info.url_scheme),
        (false, true) => format!(
            "{}://{user}:{password}@{host}:{port}/{database}",
            info.url_scheme
        ),
        (false, false) => format!("{}://{user}:{password}@{host}:{port}", info.url_scheme),
    };
    with_direct_connection(&info.url_scheme, url, *database_in_url)
}

/// A MongoDB URL connects to the named member only. A driver that discovers the replica set
/// follows the member name, the alias on the shared network, which a client outside that
/// network cannot resolve (MongoDB connection string option `directConnection`).
fn with_direct_connection(scheme: &str, url: String, has_path: bool) -> String {
    match (scheme, has_path) {
        ("mongodb", true) => format!("{url}?directConnection=true"),
        ("mongodb", false) => format!("{url}/?directConnection=true"),
        _ => url,
    }
}
