//! Tests of the mark that an app needs a deployment.

use super::container::{mount, store_domain};
use super::databases::{deployed_with_database, idle};
use super::git::git_request;
use super::*;

/// `deploy_needed` and `running_rollback` of the app. The app itself and the list of the apps
/// must agree, because the panel, MCP and the command line client read both.
async fn deploy_state(platform: &Platform, id: ShortId) -> anyhow::Result<(bool, bool)> {
    let app = platform.app(id).await?;
    let apps = platform.apps().await?;
    let listed = apps.iter().find(|app| app.id == id).context("the app")?;
    let state = (app.deploy_needed, app.running_rollback);
    assert_eq!((listed.deploy_needed, listed.running_rollback), state);
    Ok(state)
}

async fn shop_state(setup: &Setup) -> anyhow::Result<(bool, bool)> {
    deploy_state(&setup.platform, setup.app.id).await
}

/// Saves the app with a changed spec, the way the panel, MCP and the command line client do.
async fn save(setup: &Setup, change: fn(&mut AppSpec)) -> anyhow::Result<()> {
    let app = setup.platform.app(setup.app.id).await?;
    let mut request = AppRequest {
        name: app.name,
        target: app.target,
        spec: app.spec,
    };
    change(&mut request.spec);
    setup.platform.update_app(setup.app.id, request, 2).await?;
    Ok(())
}

/// Saves the app with a changed spec and returns its state.
async fn state_after(setup: &Setup, change: fn(&mut AppSpec)) -> anyhow::Result<(bool, bool)> {
    save(setup, change).await?;
    shop_state(setup).await
}

/// Runs an earlier deployment again.
async fn roll_back(setup: &Setup, to: &DeploymentEntry) -> anyhow::Result<()> {
    let rollback = setup.platform.rollback(to.id, "bob").await?;
    let rollback = finished(setup, rollback.id).await?;
    assert_eq!(rollback.status, DeploymentStatus::Running);
    Ok(())
}

async fn deploy_tag(setup: &Setup, tag: &str) -> anyhow::Result<DeploymentEntry> {
    let tag = Some(tag.parse()?);
    let entry = setup
        .platform
        .deploy_with_ref(setup.app.id, "alice", DeploymentTrigger::Manual, tag)
        .await?;
    let entry = finished(setup, entry.id).await?;
    assert_eq!(entry.status, DeploymentStatus::Running);
    Ok(entry)
}

/// Saves the environment variables of the app and returns its state.
async fn env_state(setup: &Setup, env: &[(&str, &str)]) -> anyhow::Result<(bool, bool)> {
    let env = env
        .iter()
        .map(|(key, value)| {
            Ok(EnvEntry {
                key: key.parse()?,
                value: Some((*value).into()),
                secret: true,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    setup.platform.set_env(setup.app.id, env).await?;
    shop_state(setup).await
}

fn change_image(spec: &mut AppSpec) {
    spec.source = AppSource::Image {
        image: "nginx:1.28".parse().unwrap(),
    };
}

/// The request of the user: the panel says that a deployment is necessary after a change of
/// the image, the container port or a volume. The containers keep the old values until then.
#[tokio::test]
async fn a_saved_container_setting_needs_a_deployment() -> anyhow::Result<()> {
    let changes: [fn(&mut AppSpec); 3] = [
        change_image,
        |spec| spec.port = 8080,
        |spec| spec.volumes = vec![mount("/data").unwrap()],
    ];
    let setup = setup().await?;
    // An app that never ran has no container with older settings.
    assert_eq!(shop_state(&setup).await?, (false, false));
    assert_eq!(deploy(&setup).await?.status, DeploymentStatus::Running);
    assert_eq!(shop_state(&setup).await?, (false, false));
    for change in changes {
        save(&setup, change).await?;
        assert_eq!(shop_state(&setup).await?, (true, false));
        assert_eq!(deploy(&setup).await?.status, DeploymentStatus::Running);
        assert_eq!(shop_state(&setup).await?, (false, false));
    }
    Ok(())
}

/// The request of the user: a setting of the proxy applies when it is saved, so it needs no
/// deployment. The settings that start a deployment reach no container either.
#[tokio::test]
async fn a_proxy_or_policy_setting_needs_no_deployment() -> anyhow::Result<()> {
    let setup = setup().await?;
    deploy(&setup).await?;
    store_domain(&setup, "new.example.com").await?;
    assert_eq!(shop_state(&setup).await?, (false, false));
    save(&setup, |spec| {
        spec.auto_deploy = true;
        spec.require_approval = true;
    })
    .await?;
    assert_eq!(shop_state(&setup).await?, (false, false));
    Ok(())
}

/// The containers get the environment only when they start. The same value saved again is no
/// change, and the answer must not show a value.
#[tokio::test]
async fn a_changed_environment_variable_needs_a_deployment() -> anyhow::Result<()> {
    let setup = setup().await?;
    let env = [("MODE", "s3cret-blue"), ("LEVEL", "s3cret-low")];
    env_state(&setup, &env).await?;
    deploy(&setup).await?;
    assert_eq!(env_state(&setup, &env).await?, (false, false));

    let changed = [("MODE", "s3cret-green"), ("LEVEL", "s3cret-low")];
    let added = [env[0], env[1], ("EXTRA", "s3cret-new")];
    let renamed = [("MODUS", "s3cret-blue"), ("LEVEL", "s3cret-low")];
    for other in [&changed[..], &added[..], &renamed[..], &env[..1]] {
        assert_eq!(env_state(&setup, other).await?, (true, false), "{other:?}");
    }
    let answer = serde_json::to_string(&setup.platform.apps().await?)?;
    assert!(!answer.contains("s3cret"));

    assert_eq!(env_state(&setup, &env).await?, (false, false));
    Ok(())
}

/// A deployment of a tag runs what the user asked for, so nothing saved waits for a
/// deployment. A new branch in the settings does.
#[tokio::test]
async fn a_deployed_tag_needs_no_deployment_until_the_branch_changes() -> anyhow::Result<()> {
    let setup = setup_with(git_request()?).await?;
    let tagged = deploy_tag(&setup, "v1.2.0").await?;
    assert_eq!(shop_state(&setup).await?, (false, false));

    deploy(&setup).await?;
    roll_back(&setup, &tagged).await?;
    assert_eq!(shop_state(&setup).await?, (false, true));

    let moved = state_after(&setup, |spec| {
        spec.set_source_branch("next".parse().unwrap());
    });
    assert_eq!(moved.await?, (true, true));
    Ok(())
}

/// The decision of the user: after a rollback the notice stays, with its own text, because a
/// deployment brings the saved settings back.
#[tokio::test]
async fn a_rollback_to_other_settings_needs_a_deployment() -> anyhow::Result<()> {
    let setup = setup().await?;
    let first = deploy(&setup).await?;
    save(&setup, change_image).await?;
    deploy(&setup).await?;

    roll_back(&setup, &first).await?;
    assert_eq!(shop_state(&setup).await?, (true, true));

    deploy(&setup).await?;
    assert_eq!(shop_state(&setup).await?, (false, false));
    Ok(())
}

/// Docker changes the limits of a running container in place, but it cannot remove one
/// (`POST /containers/{id}/update` ignores a missing or zero memory limit).
#[tokio::test]
async fn only_a_limit_that_the_container_did_not_take_needs_a_deployment() -> anyhow::Result<()> {
    let setup = setup().await?;
    let deployment = deploy(&setup).await?;
    let container = container_of(&setup, &deployment);
    let limited = state_after(&setup, |spec| spec.limits.memory_bytes = Some(64 << 20));
    assert_eq!(limited.await?, (false, false));
    let taken = setup.runtime.state().limits.get(&container).copied();
    assert_eq!(
        taken.context("the limits")?.memory_bytes,
        Some(64 << 20),
        "the running container has the limit"
    );

    let removed = state_after(&setup, |spec| spec.limits.memory_bytes = None);
    assert_eq!(removed.await?, (true, false));

    deploy(&setup).await?;
    assert_eq!(shop_state(&setup).await?, (false, false));
    setup.runtime.state().containers.clear();
    let missing = state_after(&setup, |spec| spec.limits.pids_limit = Some(100));
    assert_eq!(missing.await?, (true, false));
    Ok(())
}

/// Docker removes the process limit of a running container (the Docker API reference of
/// `POST /containers/{id}/update`: 0 or -1 is unlimited), so a removed process limit reaches
/// the running container and needs no deployment.
#[tokio::test]
async fn a_removed_process_limit_needs_no_deployment() -> anyhow::Result<()> {
    let setup = setup().await?;
    let deployment = deploy(&setup).await?;
    let container = container_of(&setup, &deployment);
    let limited = state_after(&setup, |spec| spec.limits.pids_limit = Some(100));
    assert_eq!(limited.await?, (false, false));

    let removed = state_after(&setup, |spec| spec.limits.pids_limit = None);
    assert_eq!(removed.await?, (false, false));
    let taken = setup.runtime.state().limits.get(&container).copied();
    assert_eq!(taken.context("the limits")?.pids_limit, None);
    Ok(())
}

/// The swap limit is a part of the memory limit: without its own value it is twice the memory
/// limit (the Docker documentation of `--memory-swap`), and the running container takes that
/// value with the memory limit. So a removed swap limit needs no deployment.
#[tokio::test]
async fn a_removed_swap_limit_follows_the_memory_limit() -> anyhow::Result<()> {
    let setup = setup().await?;
    deploy(&setup).await?;
    let own_swap = state_after(&setup, |spec| {
        spec.limits.memory_bytes = Some(64 << 20);
        spec.limits.memory_swap_bytes = Some(256 << 20);
    });
    assert_eq!(own_swap.await?, (false, false));
    let no_swap = state_after(&setup, |spec| spec.limits.memory_swap_bytes = None);
    assert_eq!(no_swap.await?, (false, false));
    Ok(())
}

/// A password reset changes the password inside the running database, so the database needs
/// no deployment.
#[tokio::test]
async fn a_database_needs_no_deployment_after_a_password_reset() -> anyhow::Result<()> {
    let (platform, _runtime, linked, _dir, _port) = deployed_with_database(false).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    platform
        .reset_database_password(db_id, None, "alice")
        .await?;
    idle(&platform, &[db_id, linked.id]).await?;
    assert_eq!(deploy_state(&platform, db_id).await?, (false, false));
    Ok(())
}

/// One damaged row must not hide the other apps, and nothing shows that the containers of the
/// damaged one have the saved settings.
#[tokio::test]
async fn an_unreadable_snapshot_needs_a_deployment_and_hides_no_app() -> anyhow::Result<()> {
    let setup = setup().await?;
    let deployment = deploy(&setup).await?;
    let other = setup.platform.add_app(request("other"), 3).await?;
    sqlx::query("UPDATE deployments SET spec = '{' WHERE id = ?")
        .bind(deployment.id.to_string())
        .execute(setup.platform.store.pool())
        .await?;
    assert_eq!(shop_state(&setup).await?, (true, false));
    assert_eq!(
        deploy_state(&setup.platform, other.id).await?,
        (false, false)
    );
    Ok(())
}
