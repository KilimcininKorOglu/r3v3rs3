//! Tests of deployments that wait for an approval.

use super::*;

#[tokio::test]
async fn an_app_with_require_approval_waits_and_can_be_approved() -> anyhow::Result<()> {
    let mut req = request("shop");
    req.spec.require_approval = true;
    let setup = setup_with(req).await?;
    let entry = setup
        .platform
        .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
        .await?;
    assert_eq!(entry.status, DeploymentStatus::PendingApproval);
    assert_eq!(
        entry.message.as_deref(),
        Some("Waiting for manual approval")
    );
    assert!(setup.runtime.names().is_empty());

    let approved = setup.platform.approve_deployment(entry.id, "bob").await?;
    assert_ne!(approved.status, DeploymentStatus::PendingApproval);
    let final_dep = finished(&setup, entry.id).await?;
    assert_eq!(final_dep.status, DeploymentStatus::Running);
    assert_eq!(setup.runtime.names(), [container_of(&setup, &final_dep)]);
    Ok(())
}

#[tokio::test]
async fn a_pending_deployment_can_be_rejected() -> anyhow::Result<()> {
    let mut req = request("shop");
    req.spec.require_approval = true;
    let setup = setup_with(req).await?;
    let entry = setup
        .platform
        .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
        .await?;
    assert_eq!(entry.status, DeploymentStatus::PendingApproval);

    let rejected = setup.platform.reject_deployment(entry.id, "lead").await?;
    assert_eq!(rejected.status, DeploymentStatus::Cancelled);
    assert_eq!(rejected.message.as_deref(), Some("Rejected by lead"));
    assert!(setup.runtime.names().is_empty());

    let err = setup.platform.approve_deployment(entry.id, "bob").await;
    assert!(err.is_err());
    Ok(())
}

#[tokio::test]
async fn a_pending_deployment_can_be_cancelled() -> anyhow::Result<()> {
    let mut req = request("shop");
    req.spec.require_approval = true;
    let setup = setup_with(req).await?;
    let entry = setup
        .platform
        .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
        .await?;
    assert_eq!(entry.status, DeploymentStatus::PendingApproval);

    let cancelled = setup.platform.cancel_deployment(entry.id, "lead").await?;
    assert_eq!(cancelled.status, DeploymentStatus::Cancelled);
    assert_eq!(cancelled.message.as_deref(), Some("Rejected by lead"));
    assert!(setup.runtime.names().is_empty());

    let err = setup.platform.cancel_deployment(entry.id, "lead").await;
    assert!(err.is_err());
    Ok(())
}

/// A deployment that serves cannot be cancelled: the refusal names the reason and the
/// deployment keeps running.
#[tokio::test]
async fn cancelling_completed_deployment_returns_not_active() -> anyhow::Result<()> {
    let setup = setup().await?;
    let dep = deploy(&setup).await?;
    assert_eq!(dep.status, DeploymentStatus::Running);
    let Err(err) = setup.platform.cancel_deployment(dep.id, "admin").await else {
        anyhow::bail!("a serving deployment was cancelled");
    };
    let err = crate::platform::tests::api_error(err);
    assert!(matches!(err, Error::DeploymentNotActive { .. }));
    let stored = setup.platform.deployment(dep.id).await?;
    assert_eq!(stored.status, DeploymentStatus::Running);
    Ok(())
}
