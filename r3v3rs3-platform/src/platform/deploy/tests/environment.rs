//! Tests of the environment values and the deploy hooks.

use super::*;

#[tokio::test]
async fn git_config_env_applied_during_deploy() -> anyhow::Result<()> {
    let setup = setup().await?;
    setup.fetcher.state().env_files.push((
        ".env".into(),
        "DB_HOST=git-host\nAPP_PORT=8080\nOVERRIDE_ME=git-val\n".into(),
    ));
    let mut app = setup.app.clone();
    app.spec.git_config = Some(r3v3rs3_api::platform::GitConfigFile {
        repository: Some("https://github.com/example/config.git".parse()?),
        branch: None,
        path: ".env".parse()?,
    });
    let req = AppRequest {
        name: app.name,
        target: app.target,
        spec: app.spec,
    };
    setup.platform.update_app(setup.app.id, req, 1).await?;
    let override_var = r3v3rs3_api::platform::EnvEntry {
        key: "OVERRIDE_ME".parse()?,
        value: Some("panel-val".into()),
        secret: false,
    };
    setup
        .platform
        .set_env(setup.app.id, vec![override_var])
        .await?;
    deploy(&setup).await?;
    let state = setup.runtime.state();
    let last_spec = state.specs.last().context("container spec")?;
    let get_env = |k: &str| {
        last_spec
            .env
            .iter()
            .find(|v| v.key.as_str() == k)
            .map(|v| v.value.as_str())
    };
    assert_eq!(get_env("DB_HOST"), Some("git-host"));
    assert_eq!(get_env("APP_PORT"), Some("8080"));
    assert_eq!(get_env("OVERRIDE_ME"), Some("panel-val"));
    Ok(())
}

/// Lets the app read `path` of its configuration repository at each deployment.
async fn set_git_config(setup: &Setup, path: &str) -> anyhow::Result<()> {
    let mut spec = setup.app.spec.clone();
    spec.git_config = Some(r3v3rs3_api::platform::GitConfigFile {
        repository: Some("https://git.example.com/team/config.git".parse()?),
        branch: None,
        path: path.parse()?,
    });
    let request = AppRequest {
        name: setup.app.name.clone(),
        target: setup.app.target,
        spec,
    };
    setup.platform.update_app(setup.app.id, request, 1).await?;
    Ok(())
}

/// The checkouts of configuration repositories that are still on the disk.
fn git_config_checkouts(setup: &Setup) -> anyhow::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&setup.platform.build_dir)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.retain(|name| name.starts_with("git-env-"));
    Ok(names)
}

/// The attack: git keeps the symbolic links of a repository, so everyone who can push to it
/// could read a file of the host into a container, or fill the memory with an endless file.
#[tokio::test]
async fn a_git_config_file_cannot_leave_its_repository() -> anyhow::Result<()> {
    let setup = setup().await?;
    let host = setup.dir.0.join("host");
    std::fs::create_dir_all(&host)?;
    std::fs::write(host.join("secret.env"), "HOST_SECRET=leaked\n")?;
    {
        let mut state = setup.fetcher.state();
        state.links = vec![
            ("link.env".into(), host.join("secret.env")),
            ("linked".into(), host.clone()),
        ];
        let oversized = format!("LARGE={}\n", "x".repeat(1 << 20));
        state.env_files.push(("large.env".into(), oversized));
    }
    let mut deployed = Vec::new();
    for path in ["link.env", "linked/secret.env", "large.env", "app"] {
        set_git_config(&setup, path).await?;
        let deployment = deploy(&setup).await?;
        if deployment.status != DeploymentStatus::Failed {
            deployed.push(path);
        }
        let message = deployment.message.unwrap_or_default();
        assert!(!message.contains("leaked"), "{path}: {message}");
    }
    assert_eq!(deployed, Vec::<&str>::new());
    assert!(setup.runtime.state().specs.is_empty());
    assert_eq!(git_config_checkouts(&setup)?, Vec::<String>::new());
    Ok(())
}

/// A link that stays inside the repository is a normal way to share one file.
#[tokio::test]
async fn a_git_config_file_may_be_a_link_inside_its_repository() -> anyhow::Result<()> {
    let setup = setup().await?;
    {
        let mut state = setup.fetcher.state();
        state
            .env_files
            .push(("config/shared.env".into(), "SHARED=yes\n".into()));
        state.links = vec![(".env".into(), "config/shared.env".into())];
    }
    set_git_config(&setup, ".env").await?;
    let deployment = deploy(&setup).await?;
    assert_eq!(deployment.status, DeploymentStatus::Running);
    let state = setup.runtime.state();
    let spec = state.specs.last().context("container spec")?;
    let shared = spec.env.iter().find(|var| var.key.as_str() == "SHARED");
    assert_eq!(shared.map(|var| var.value.as_str()), Some("yes"));
    Ok(())
}

async fn create_test_env_group(
    platform: &Platform,
    name: &str,
    shared: (&str, &str),
    chain: &str,
    now: u64,
) -> anyhow::Result<ShortId> {
    let group = platform
        .create_env_group(
            r3v3rs3_api::platform::EnvGroupSpec {
                name: name.to_string(),
                description: None,
                variables: vec![
                    EnvEntry {
                        key: shared.0.parse()?,
                        value: Some(shared.1.to_string()),
                        secret: false,
                    },
                    EnvEntry {
                        key: "OVERRIDE_CHAIN".parse()?,
                        value: Some(chain.to_string()),
                        secret: false,
                    },
                ],
            },
            now,
        )
        .await?;
    Ok(group.id)
}

#[tokio::test]
async fn env_groups_applied_during_deploy_with_precedence() -> anyhow::Result<()> {
    let setup = setup().await?;
    let g1 = create_test_env_group(
        &setup.platform,
        "Group 1",
        ("SHARED_ONE", "val-1"),
        "group1-val",
        100,
    )
    .await?;
    let g2 = create_test_env_group(
        &setup.platform,
        "Group 2",
        ("SHARED_TWO", "val-2"),
        "group2-val",
        200,
    )
    .await?;

    let mut app = setup.app.clone();
    app.spec.env_groups = vec![g1, g2];
    let req = AppRequest {
        name: app.name,
        target: app.target,
        spec: app.spec,
    };
    setup.platform.update_app(setup.app.id, req, 300).await?;

    let override_var = EnvEntry {
        key: "OVERRIDE_CHAIN".parse()?,
        value: Some("app-val".into()),
        secret: false,
    };
    setup
        .platform
        .set_env(setup.app.id, vec![override_var])
        .await?;

    deploy(&setup).await?;
    let state = setup.runtime.state();
    let last_spec = state.specs.last().context("container spec")?;
    assert_eq!(env_value(last_spec, "SHARED_ONE"), Some("val-1"));
    assert_eq!(env_value(last_spec, "SHARED_TWO"), Some("val-2"));
    assert_eq!(env_value(last_spec, "OVERRIDE_CHAIN"), Some("app-val"));
    Ok(())
}

async fn setup_project_with_env(platform: &Platform) -> anyhow::Result<(ShortId, ShortId)> {
    let project = platform
        .create_project(
            r3v3rs3_api::platform::ProjectSpec {
                name: "E-Commerce".into(),
                description: None,
                default_environments: vec!["production".into()],
            },
            100,
        )
        .await?;
    let env_id = project.environments[0].id;
    platform
        .set_environment_env(
            project.id,
            env_id,
            r3v3rs3_api::platform::EnvironmentEnvSpec {
                variables: vec![
                    EnvEntry {
                        key: "ENV_SHARED".parse()?,
                        value: Some("env-prod-val".into()),
                        secret: false,
                    },
                    EnvEntry {
                        key: "OVERRIDE_VAR".parse()?,
                        value: Some("env-val".into()),
                        secret: false,
                    },
                ],
            },
        )
        .await?;
    Ok((project.id, env_id))
}

#[tokio::test]
async fn project_environment_env_applied_during_deploy_with_precedence() -> anyhow::Result<()> {
    let setup = setup().await?;
    let (project_id, env_id) = setup_project_with_env(&setup.platform).await?;

    let mut app = setup.app.clone();
    app.spec.project_id = Some(project_id);
    app.spec.environment_id = Some(env_id);
    let req = AppRequest {
        name: app.name,
        target: app.target,
        spec: app.spec,
    };
    setup.platform.update_app(setup.app.id, req, 200).await?;

    setup
        .platform
        .set_env(
            setup.app.id,
            vec![EnvEntry {
                key: "OVERRIDE_VAR".parse()?,
                value: Some("app-override-val".into()),
                secret: false,
            }],
        )
        .await?;

    deploy(&setup).await?;
    let state = setup.runtime.state();
    let last_spec = state.specs.last().context("container spec")?;
    assert_eq!(env_value(last_spec, "ENV_SHARED"), Some("env-prod-val"));
    assert_eq!(
        env_value(last_spec, "OVERRIDE_VAR"),
        Some("app-override-val")
    );
    Ok(())
}

fn env_value<'a>(spec: &'a ContainerSpec, key: &str) -> Option<&'a str> {
    spec.env
        .iter()
        .find(|v| v.key.as_str() == key)
        .map(|v| v.value.as_str())
}

#[tokio::test]
async fn pre_deploy_hook_success_runs_and_deploys() -> anyhow::Result<()> {
    let setup = setup().await?;
    let mut app = setup.app.clone();
    app.spec.lifecycle_hooks = Some(r3v3rs3_api::platform::DeploymentLifecycleHooks {
        pre_deploy: Some("echo migrate".into()),
        post_deploy: Some("echo warmup".into()),
    });
    let req = AppRequest {
        name: app.name,
        target: app.target,
        spec: app.spec,
    };
    setup.platform.update_app(setup.app.id, req, 200).await?;
    let dep = deploy(&setup).await?;
    assert_eq!(dep.status, DeploymentStatus::Running);
    Ok(())
}

#[tokio::test]
async fn pre_deploy_hook_failure_aborts_deployment() -> anyhow::Result<()> {
    let setup = setup().await?;
    let first = deploy(&setup).await?;
    assert_eq!(first.status, DeploymentStatus::Running);

    setup.runtime.state().hook_fail = true;
    let mut app = setup.app.clone();
    app.spec.lifecycle_hooks = Some(r3v3rs3_api::platform::DeploymentLifecycleHooks {
        pre_deploy: Some("fail migrate".into()),
        post_deploy: None,
    });
    let req = AppRequest {
        name: app.name,
        target: app.target,
        spec: app.spec,
    };
    setup.platform.update_app(setup.app.id, req, 300).await?;
    let second = deploy(&setup).await?;
    assert_eq!(second.status, DeploymentStatus::Failed);
    assert!(
        second
            .message
            .unwrap_or_default()
            .contains("pre-deploy hook")
    );
    Ok(())
}
