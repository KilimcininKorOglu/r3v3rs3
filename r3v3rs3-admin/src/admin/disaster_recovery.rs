use super::openapi::ErrorResponses;
use super::platform::platform_error;
use super::{AppError, AppState};
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use crate::platform::disaster_recovery::{
    create_dr_backup, delete_dr_backup, list_dr_backups, open_dr_backup,
};
use crate::platform::dr_replica::{
    delete_s3_dr_backup, list_s3_dr_backups, open_s3_dr_backup, replicate_dr_backup,
    stage_s3_restore,
};
use crate::platform::dr_restore::{StagedRestore, stage_backup_restore, stage_uploaded_restore};
use crate::server::upgrade::ProcessRequest;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::{Extension, Json};
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::platform::{
    CreateDisasterRecoveryRequest, DisasterRecoveryBackupEntry, RestoreDisasterRecoveryRequest,
    S3DisasterRecoveryBackup,
};
use tokio::sync::mpsc::Permit;
use tokio::sync::mpsc::error::TrySendError;

/// Lists all disaster recovery backups.
#[utoipa::path(
    get,
    path = "/backups",
    tag = "platform",
    operation_id = "list_disaster_recovery_backups",
    responses((status = 200, description = "The disaster recovery backups.", body = Vec<DisasterRecoveryBackupEntry>), ErrorResponses)
)]
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Vec<DisasterRecoveryBackupEntry>>, AppError> {
    caller.authorize_platform(Permission::Admin)?;
    let config_dir = state.data.lock().await.app_info.config_path.clone();
    let backups = list_dr_backups(&config_dir).await.map_err(platform_error)?;
    Ok(Json(backups))
}

/// Creates a new disaster recovery backup.
#[utoipa::path(
    post,
    path = "/backups",
    tag = "platform",
    operation_id = "create_disaster_recovery_backup",
    request_body = CreateDisasterRecoveryRequest,
    responses((status = 200, description = "The new disaster recovery backup.", body = DisasterRecoveryBackupEntry), ErrorResponses)
)]
pub async fn create(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Json(request): Json<CreateDisasterRecoveryRequest>,
) -> Result<Json<DisasterRecoveryBackupEntry>, AppError> {
    caller.authorize_platform(Permission::Admin)?;
    let config_dir = state.data.lock().await.app_info.config_path.clone();
    let passphrase = request.passphrase.as_deref();
    let mut entry = create_dr_backup(&config_dir, passphrase, request.include_backups)
        .await
        .map_err(platform_error)?;
    let summary = format!("{} files, {} bytes", entry.files_count, entry.size);
    audit_create(&state, &caller, &entry.id, summary).await;

    if request.upload_s3
        && let Err(err) = replicate(&state, &caller, &config_dir, &mut entry).await
    {
        let summary = "the copy to S3 failed, the local backup stays".to_string();
        audit_create(&state, &caller, &entry.id, summary).await;
        return Err(err);
    }
    Ok(Json(entry))
}

async fn audit_create(state: &AppState, caller: &Caller, id: &str, summary: String) {
    let record = AuditRecord::new(AuditAction::CreateDisasterRecoveryBackup)
        .id(id)
        .summary(summary);
    state
        .record_audit(&caller.username, caller.client, record)
        .await;
}

/// Copies the backup to the S3 target. The platform holds the target, so there is none without it.
async fn replicate(
    state: &AppState,
    caller: &Caller,
    config_dir: &std::path::Path,
    entry: &mut DisasterRecoveryBackupEntry,
) -> Result<(), AppError> {
    let platform = match state.platform(caller, Permission::Admin).await {
        Err(AppError::R3v3rs3(Error::PlatformDisabled)) => return Ok(()),
        platform => platform?,
    };
    replicate_dr_backup(config_dir, entry, &platform)
        .await
        .map_err(platform_error)
}

/// Downloads one disaster recovery backup bundle.
#[utoipa::path(
    get,
    path = "/backups/{id}/download",
    tag = "platform",
    operation_id = "download_disaster_recovery_backup",
    params(("id" = String, Path, description = "Disaster recovery backup id.")),
    responses((status = 200, description = "The encrypted bundle file.", content_type = "application/octet-stream"), ErrorResponses)
)]
pub async fn download(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    caller.authorize_platform(Permission::Admin)?;
    let config_dir = state.data.lock().await.app_info.config_path.clone();
    let file = open_dr_backup(&config_dir, &id)
        .await
        .map_err(platform_error)?;
    let kind = ("application/octet-stream", "backup.r3bundle");
    Ok(super::backups::file_response(
        file,
        kind,
        &format!("{id}.r3bundle"),
    ))
}

/// Deletes one disaster recovery backup.
#[utoipa::path(
    delete,
    path = "/backups/{id}",
    tag = "platform",
    operation_id = "delete_disaster_recovery_backup",
    params(("id" = String, Path, description = "Disaster recovery backup id.")),
    responses((status = 200, description = "The backup is deleted."), ErrorResponses)
)]
pub async fn delete(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Result<Json<()>, AppError> {
    caller.authorize_platform(Permission::Admin)?;
    let config_dir = state.data.lock().await.app_info.config_path.clone();
    delete_dr_backup(&config_dir, &id)
        .await
        .map_err(platform_error)?;
    Ok(Json(()))
}

/// Leaves the checked bundle for the next start, because the running server has its database
/// open, and asks the server process to start again. Both audit logs get the record: the running
/// one and the one that replaces it.
async fn commit_restore(
    state: &AppState,
    caller: &Caller,
    staged: StagedRestore,
    record: AuditRecord,
) -> Result<Json<usize>, AppError> {
    let restart = reserve_restart(state).map_err(platform_error)?;
    staged
        .record_audit(&caller.username, caller.client, record.clone())
        .await
        .map_err(platform_error)?;
    let restored = staged.commit().map_err(platform_error)?;
    if let Some(restart) = restart {
        restart.send(ProcessRequest::Restart);
    }
    state
        .record_audit(&caller.username, caller.client, record)
        .await;
    Ok(Json(restored))
}

/// Holds the place of the restart request, so no bundle is left for a restart that nobody does.
/// Returns `None` when the process already stops: its next start, or the process that took its
/// ports over, loads the bundle.
fn reserve_restart(state: &AppState) -> anyhow::Result<Option<Permit<'_, ProcessRequest>>> {
    match state.process.try_reserve() {
        Ok(permit) => Ok(Some(permit)),
        Err(TrySendError::Closed(())) => Ok(None),
        Err(TrySendError::Full(())) => {
            anyhow::bail!("another upgrade or restart of the server already waits")
        }
    }
}

/// Restores platform state from a local disaster recovery backup ID.
#[utoipa::path(
    post,
    path = "/backups/{id}/restore",
    tag = "platform",
    operation_id = "restore_disaster_recovery_backup",
    params(("id" = String, Path, description = "Disaster recovery backup id.")),
    request_body = RestoreDisasterRecoveryRequest,
    responses((status = 200, description = "The disaster recovery backup was restored. The server restarts itself to load it."), ErrorResponses)
)]
pub async fn restore(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Json(request): Json<RestoreDisasterRecoveryRequest>,
) -> Result<Json<usize>, AppError> {
    caller.authorize_platform(Permission::Admin)?;
    let config_dir = state.data.lock().await.app_info.config_path.clone();
    let staged = stage_backup_restore(&config_dir, &id, request.passphrase.as_deref())
        .await
        .map_err(platform_error)?;
    let record = AuditRecord::new(AuditAction::RestoreDisasterRecoveryBackup)
        .id(&id)
        .summary(format!("{} files restored", staged.files()));
    commit_restore(&state, &caller, staged, record).await
}

/// Lists the copies of disaster recovery backups in the S3 bucket of the backup settings, newest
/// first, also the copies of backups that this server does not have.
#[utoipa::path(
    get,
    path = "/s3/backups",
    tag = "platform",
    operation_id = "list_s3_disaster_recovery_backups",
    responses((status = 200, description = "The copies in the S3 bucket.", body = Vec<S3DisasterRecoveryBackup>), ErrorResponses)
)]
pub async fn list_s3(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Vec<S3DisasterRecoveryBackup>>, AppError> {
    let platform = state.platform(&caller, Permission::Admin).await?;
    let copies = list_s3_dr_backups(&platform)
        .await
        .map_err(platform_error)?;
    Ok(Json(copies))
}

/// Downloads the S3 copy of one disaster recovery backup.
#[utoipa::path(
    get,
    path = "/s3/backups/{id}/download",
    tag = "platform",
    operation_id = "download_s3_disaster_recovery_backup",
    params(("id" = String, Path, description = "Disaster recovery backup id.")),
    responses((status = 200, description = "The encrypted bundle file.", content_type = "application/octet-stream"), ErrorResponses)
)]
pub async fn download_s3(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let platform = state.platform(&caller, Permission::Admin).await?;
    let config_dir = state.data.lock().await.app_info.config_path.clone();
    let file = open_s3_dr_backup(&config_dir, &platform, &id)
        .await
        .map_err(platform_error)?;
    let kind = ("application/octet-stream", "backup.r3bundle");
    Ok(super::backups::file_response(
        file,
        kind,
        &format!("{id}.r3bundle"),
    ))
}

/// Restores platform state from the S3 copy of a disaster recovery backup.
#[utoipa::path(
    post,
    path = "/s3/backups/{id}/restore",
    tag = "platform",
    operation_id = "restore_s3_disaster_recovery_backup",
    params(("id" = String, Path, description = "Disaster recovery backup id.")),
    request_body = RestoreDisasterRecoveryRequest,
    responses((status = 200, description = "The disaster recovery backup was restored. The server restarts itself to load it."), ErrorResponses)
)]
pub async fn restore_s3(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Json(request): Json<RestoreDisasterRecoveryRequest>,
) -> Result<Json<usize>, AppError> {
    let platform = state.platform(&caller, Permission::Admin).await?;
    let config_dir = state.data.lock().await.app_info.config_path.clone();
    let passphrase = request.passphrase.as_deref();
    let staged = stage_s3_restore(&config_dir, &platform, &id, passphrase)
        .await
        .map_err(platform_error)?;
    let record = AuditRecord::new(AuditAction::RestoreS3DisasterRecoveryBackup)
        .id(&id)
        .summary(format!("{} files restored from S3", staged.files()));
    commit_restore(&state, &caller, staged, record).await
}

/// Deletes the S3 copy of one disaster recovery backup. The backup on the server stays.
#[utoipa::path(
    delete,
    path = "/s3/backups/{id}",
    tag = "platform",
    operation_id = "delete_s3_disaster_recovery_backup",
    params(("id" = String, Path, description = "Disaster recovery backup id.")),
    responses((status = 200, description = "The copy is deleted."), ErrorResponses)
)]
pub async fn delete_s3(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Result<Json<()>, AppError> {
    let platform = state.platform(&caller, Permission::Admin).await?;
    let config_dir = state.data.lock().await.app_info.config_path.clone();
    delete_s3_dr_backup(&config_dir, &platform, &id)
        .await
        .map_err(platform_error)?;
    let record = AuditRecord::new(AuditAction::DeleteS3DisasterRecoveryBackup).id(&id);
    state
        .record_audit(&caller.username, caller.client, record)
        .await;
    Ok(Json(()))
}

/// Restores platform state from an uploaded `.r3bundle` payload.
#[utoipa::path(
    post,
    path = "/restore-upload",
    tag = "platform",
    operation_id = "restore_disaster_recovery_upload",
    responses((status = 200, description = "The uploaded disaster recovery backup was restored. The server restarts itself to load it."), ErrorResponses)
)]
pub async fn restore_upload(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<usize>, AppError> {
    caller.authorize_platform(Permission::Admin)?;
    let passphrase = headers.get("x-passphrase").and_then(|v| v.to_str().ok());
    let config_dir = state.data.lock().await.app_info.config_path.clone();
    // The body streams to the disk; the free space bounds it while it arrives.
    let staged = stage_uploaded_restore(&config_dir, body.into_data_stream(), passphrase)
        .await
        .map_err(platform_error)?;
    let record = AuditRecord::new(AuditAction::RestoreDisasterRecoveryUpload)
        .summary(format!("{} files restored from upload", staged.files()));
    commit_restore(&state, &caller, staged, record).await
}
