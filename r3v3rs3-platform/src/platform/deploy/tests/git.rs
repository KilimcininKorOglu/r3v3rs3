//! Tests of Git deployments.

use super::*;

/// The app `site` that builds `app/Dockerfile` of the branch `release`.
pub(super) fn git_request() -> anyhow::Result<AppRequest> {
    let mut site = request("site");
    site.spec.source = AppSource::Git {
        connection: None,
        repository: "https://git.example.com/team/site.git".parse()?,
        branch: "release".parse()?,
        context: "app".parse()?,
        dockerfile: "Dockerfile".parse()?,
    };
    Ok(site)
}

/// The tags of the images that the deployments of the app built.
fn built_tags(setup: &Setup) -> Vec<String> {
    let prefix = format!("r3v3rs3/{}:", setup.app.id);
    let state = setup.runtime.state();
    state
        .images
        .keys()
        .filter(|name| name.starts_with(&prefix))
        .cloned()
        .collect()
}

fn tar_entries(archive: &[u8]) -> anyhow::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in tar::Archive::new(archive).entries()? {
        names.push(entry?.path()?.to_string_lossy().into_owned());
    }
    Ok(names)
}

/// The BuildKit settings of the app reach the runtime, and a failed BuildKit build fails the
/// deployment instead of a silent build without BuildKit.
#[tokio::test]
async fn a_buildkit_app_builds_with_its_settings_and_fails_visibly() -> anyhow::Result<()> {
    let mut request = git_request()?;
    let buildkit = r3v3rs3_api::platform::BuildKitConfig {
        enabled: true,
        ..Default::default()
    };
    request.spec.buildkit = Some(buildkit.clone());
    let setup = setup_with(request).await?;
    let deployment = deploy(&setup).await?;
    assert_eq!(deployment.status, DeploymentStatus::Running);
    assert_eq!(
        setup.runtime.state().builds[0].buildkit.as_ref(),
        Some(&buildkit)
    );
    setup.runtime.state().build_error = Some("BuildKit build failed".into());
    let failed = deploy(&setup).await?;
    assert_eq!(failed.status, DeploymentStatus::Failed);
    assert!(
        failed
            .message
            .as_deref()
            .is_some_and(|message| message.contains("BuildKit build failed")),
        "{failed:?}"
    );
    assert_eq!(setup.runtime.state().builds.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_git_deployment_builds_its_image_from_the_checkout() -> anyhow::Result<()> {
    let setup = setup_with(git_request()?).await?;
    let deployment = deploy(&setup).await?;
    assert_eq!(deployment.status, DeploymentStatus::Running);
    assert_eq!(deployment.commit_sha.as_deref(), Some(COMMIT));
    assert_eq!(
        setup.fetcher.state().fetched,
        [(
            "https://git.example.com/team/site.git".to_string(),
            "release".to_string(),
            None
        )]
    );
    let state = setup.runtime.state();
    let [build] = state.builds.as_slice() else {
        bail!("one build expected");
    };
    assert_eq!(
        build.tag,
        format!("r3v3rs3/{}:{}", setup.app.id, deployment.id)
    );
    assert_eq!(build.dockerfile, "Dockerfile");
    let entries = tar_entries(&build.context)?;
    assert!(
        entries.iter().any(|name| name == "Dockerfile"),
        "{entries:?}"
    );
    assert!(
        !entries.iter().any(|name| name.contains(".git")),
        "{entries:?}"
    );
    assert_eq!(
        deployment.image_digest.as_deref(),
        Some(state.images[&build.tag].id.as_str())
    );
    assert!(
        !setup
            .platform
            .build_dir
            .join(deployment.id.to_string())
            .exists()
    );
    Ok(())
}

/// The tokens of the fetches, in their order.
fn fetched_tokens(setup: &Setup) -> Vec<Option<String>> {
    let state = setup.fetcher.state();
    state
        .fetched
        .iter()
        .map(|(_, _, token)| token.clone())
        .collect()
}

const TOKEN: &str = "ghp_s3cr3tT0ken";

/// Whether the database file holds `needle` in plain text.
fn database_contains(setup: &Setup, needle: &str) -> anyhow::Result<bool> {
    let database = std::fs::read(setup.dir.0.join(super::super::super::DATABASE_FILE))?;
    let needle = needle.as_bytes();
    Ok(database.windows(needle.len()).any(|w| w == needle))
}

#[tokio::test]
async fn a_git_token_is_one_word_of_printable_ascii() -> anyhow::Result<()> {
    let setup = setup_with(git_request()?).await?;
    for invalid in ["", "two words", "line\nbreak", &"x".repeat(4097)] {
        let result = setup.platform.set_git_token(setup.app.id, invalid).await;
        let err = result.unwrap_err().downcast::<Error>()?;
        assert!(matches!(err, Error::InvalidContainerSpec { .. }));
    }
    Ok(())
}

#[tokio::test]
async fn the_git_token_reaches_only_the_clone() -> anyhow::Result<()> {
    let setup = setup_with(git_request()?).await?;
    let app = setup.platform.set_git_token(setup.app.id, TOKEN).await?;
    assert!(app.git_token_set);
    assert!(!serde_json::to_string(&app)?.contains(TOKEN));
    // The database holds only the sealed token.
    assert!(!database_contains(&setup, TOKEN)?);
    deploy(&setup).await?;

    let app = setup.platform.delete_git_token(setup.app.id).await?;
    assert!(!app.git_token_set);
    deploy(&setup).await?;
    let credential = format!("x-access-token:{TOKEN}");
    assert_eq!(fetched_tokens(&setup), [Some(credential), None]);
    Ok(())
}

#[tokio::test]
async fn a_failed_build_fails_the_deployment_without_a_container() -> anyhow::Result<()> {
    let setup = setup_with(git_request()?).await?;
    setup.runtime.state().build_error = Some("RUN make exited with 2".into());
    let failed = deploy(&setup).await?;
    assert_eq!(failed.status, DeploymentStatus::Failed);
    let message = failed.message.context("message")?;
    assert!(message.contains("RUN make exited with 2"), "{message}");
    assert_eq!(failed.commit_sha.as_deref(), Some(COMMIT));

    setup.runtime.state().build_error = None;
    setup.fetcher.state().error = Some("repository not found".into());
    let failed = deploy(&setup).await?;
    let message = failed.message.context("message")?;
    assert!(message.contains("repository not found"), "{message}");
    assert!(failed.commit_sha.is_none());
    assert!(setup.runtime.names().is_empty());
    assert!(
        !setup
            .platform
            .build_dir
            .join(failed.id.to_string())
            .exists()
    );
    Ok(())
}

#[tokio::test]
async fn only_the_newest_built_images_stay() -> anyhow::Result<()> {
    let setup = setup_with(git_request()?).await?;
    let first = deploy(&setup).await?;
    let mut last = first.clone();
    for _ in 0..KEPT_BUILDS + 1 {
        last = deploy(&setup).await?;
    }
    let tags = built_tags(&setup);
    assert_eq!(tags.len(), KEPT_BUILDS, "{tags:?}");
    assert!(tags.contains(&format!("r3v3rs3/{}:{}", setup.app.id, last.id)));

    // The image of the first deployment is gone, so its rollback fails.
    let rollback = setup.platform.rollback(first.id, "bob").await?;
    let rollback = finished(&setup, rollback.id).await?;
    assert_eq!(rollback.status, DeploymentStatus::Failed);
    let message = rollback.message.context("message")?;
    assert!(message.contains("no longer present"), "{message}");

    setup.platform.delete_app(setup.app.id).await?;
    assert!(built_tags(&setup).is_empty());
    Ok(())
}

#[tokio::test]
async fn a_rollback_starts_a_kept_build_without_a_new_build() -> anyhow::Result<()> {
    let setup = setup_with(git_request()?).await?;
    let first = deploy(&setup).await?;
    deploy(&setup).await?;
    let rollback = setup.platform.rollback(first.id, "bob").await?;
    let rollback = finished(&setup, rollback.id).await?;
    assert_eq!(rollback.status, DeploymentStatus::Running);
    assert_eq!(rollback.image_digest, first.image_digest);
    assert_eq!(setup.runtime.state().builds.len(), 2);
    Ok(())
}
