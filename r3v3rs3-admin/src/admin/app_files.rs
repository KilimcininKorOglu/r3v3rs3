//! The files of an app: the volumes of its running container, over the archive API. Every
//! handler is admin-only, because the files hold the whole data of the app.

use super::openapi::{ErrorResponses, NotFoundResponse};
use super::platform::platform_error;
use super::{AppError, AppState};
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use crate::platform::volume_backup::OpenedFile;
use axum::{
    Extension, Json,
    body::Body,
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
};
use r3v3rs3_api::{
    audit::AuditAction,
    container::VolumeMount,
    error::Error,
    id::ShortId,
    platform::{AppEntry, FileEntry, FilePathQuery, VolumeBackupEntry},
};
use std::sync::Arc;

/// Lists the entries of a directory inside a volume of the app.
#[utoipa::path(
    get,
    path = "/{id}/files",
    tag = "platform",
    operation_id = "list_app_files",
    params(("id" = ShortId, Path, description = "App id."), FilePathQuery),
    responses((status = 200, description = "The entries of the directory.", body = [FileEntry]), NotFoundResponse, ErrorResponses)
)]
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
    Query(query): Query<FilePathQuery>,
) -> Result<Json<Vec<FileEntry>>, AppError> {
    let context = context(&state, &caller, id).await?;
    check_path(&context.app, &query.path, false)?;
    Ok(Json(
        context
            .platform
            .list_files(id, &query.path)
            .await
            .map_err(platform_error)?,
    ))
}

/// Downloads a file inside a volume of the app.
#[utoipa::path(
    get,
    path = "/{id}/files/download",
    tag = "platform",
    operation_id = "download_app_file",
    params(("id" = ShortId, Path, description = "App id."), FilePathQuery),
    responses((status = 200, description = "The content of the file.", content_type = "application/octet-stream", body = Vec<u8>), NotFoundResponse, ErrorResponses)
)]
pub async fn download(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
    Query(query): Query<FilePathQuery>,
) -> Result<impl IntoResponse, AppError> {
    let file = open(&state, &caller, id, &query).await?;
    respond(file, &query.path).await
}

/// Opens a file inside a volume of the app, before the server stores any of it.
pub(super) async fn open(
    state: &AppState,
    caller: &Caller,
    id: ShortId,
    query: &FilePathQuery,
) -> Result<OpenedFile, AppError> {
    let context = context(state, caller, id).await?;
    let mount = check_path(&context.app, &query.path, false)?;
    context
        .platform
        .open_file(id, mount.volume.as_str(), &query.path)
        .await
        .map_err(platform_error)
}

/// The download of an opened file.
pub(super) async fn respond(file: OpenedFile, path: &str) -> Result<Response, AppError> {
    let file = file.store().await.map_err(platform_error)?;
    let kind = ("application/octet-stream", "file");
    Ok(super::backups::file_response(file, kind, path).into_response())
}

/// Writes `body` into a file inside a writable volume of the app.
#[utoipa::path(
    put,
    path = "/{id}/files",
    tag = "platform",
    operation_id = "upload_app_file",
    params(("id" = ShortId, Path, description = "App id."), FilePathQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The content of the file."),
    responses((status = 200, description = "The file is written."), NotFoundResponse, ErrorResponses)
)]
pub async fn upload(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
    Query(query): Query<FilePathQuery>,
    body: Body,
) -> Result<Json<()>, AppError> {
    let context = context(&state, &caller, id).await?;
    let mount = check_path(&context.app, &query.path, true)?;
    // The body streams to disk; the platform bounds it while it arrives.
    let size = context
        .platform
        .upload_file(
            id,
            mount.volume.as_str(),
            &query.path,
            body.into_data_stream(),
        )
        .await
        .map_err(platform_error)?;
    audit(
        &state,
        &caller,
        AuditAction::UploadAppFile,
        id,
        format!("upload {} ({size} bytes)", query.path),
    )
    .await;
    Ok(Json(()))
}

/// Deletes a file or a directory inside a writable volume of the app.
#[utoipa::path(
    delete,
    path = "/{id}/files",
    tag = "platform",
    operation_id = "delete_app_file",
    params(("id" = ShortId, Path, description = "App id."), FilePathQuery),
    responses((status = 200, description = "The path is removed."), NotFoundResponse, ErrorResponses)
)]
pub async fn delete(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
    Query(query): Query<FilePathQuery>,
) -> Result<Json<()>, AppError> {
    let context = context(&state, &caller, id).await?;
    check_path(&context.app, &query.path, true)?;
    context
        .platform
        .delete_path(id, &query.path)
        .await
        .map_err(platform_error)?;
    let summary = format!("delete {}", query.path);
    audit(&state, &caller, AuditAction::DeleteAppFile, id, summary).await;
    Ok(Json(()))
}

/// Lists stored snapshots and backups of an application volume.
#[utoipa::path(
    get,
    path = "/{id}/volumes/{volume}/backups",
    tag = "platform",
    operation_id = "list_volume_backups",
    params(
        ("id" = ShortId, Path, description = "App id."),
        ("volume" = String, Path, description = "Volume name.")
    ),
    responses((status = 200, description = "The volume backups.", body = [VolumeBackupEntry]), NotFoundResponse, ErrorResponses)
)]
pub async fn list_volume_backups(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path((id, volume)): Path<(ShortId, String)>,
) -> Result<Json<Vec<VolumeBackupEntry>>, AppError> {
    let context = context(&state, &caller, id).await?;
    let entries = context
        .platform
        .list_volume_backups(id, &volume)
        .await
        .map_err(platform_error)?;
    Ok(Json(entries))
}

/// Creates a snapshot backup of an application volume.
#[utoipa::path(
    post,
    path = "/{id}/volumes/{volume}/backups",
    tag = "platform",
    operation_id = "create_volume_backup",
    params(
        ("id" = ShortId, Path, description = "App id."),
        ("volume" = String, Path, description = "Volume name.")
    ),
    responses((status = 200, description = "The created volume backup.", body = VolumeBackupEntry), NotFoundResponse, ErrorResponses)
)]
pub async fn create_volume_backup(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path((id, volume)): Path<(ShortId, String)>,
) -> Result<Json<VolumeBackupEntry>, AppError> {
    let context = context(&state, &caller, id).await?;
    let entry = context
        .platform
        .create_volume_backup(id, &volume)
        .await
        .map_err(platform_error)?;
    audit(
        &state,
        &caller,
        AuditAction::CreateVolumeBackup,
        id,
        format!("backup volume {volume} ({})", entry.id),
    )
    .await;
    Ok(Json(entry))
}

/// Downloads a compressed volume snapshot archive.
#[utoipa::path(
    get,
    path = "/{id}/volumes/{volume}/backups/{backup_id}/download",
    tag = "platform",
    operation_id = "download_volume_backup",
    params(
        ("id" = ShortId, Path, description = "App id."),
        ("volume" = String, Path, description = "Volume name."),
        ("backup_id" = String, Path, description = "Backup id.")
    ),
    responses((status = 200, description = "The volume backup archive.", content_type = "application/gzip", body = Vec<u8>), NotFoundResponse, ErrorResponses)
)]
pub async fn download_volume_backup(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path((id, volume, backup_id)): Path<(ShortId, String, String)>,
) -> Result<impl IntoResponse, AppError> {
    let context = context(&state, &caller, id).await?;
    let file = context
        .platform
        .open_volume_backup(id, &volume, &backup_id)
        .await
        .map_err(platform_error)?;
    let filename = format!("{volume}-{backup_id}.tar.gz");
    let kind = ("application/gzip", "backup.tar.gz");
    Ok(super::backups::file_response(file, kind, &filename))
}

/// Restores a volume snapshot into the container.
#[utoipa::path(
    post,
    path = "/{id}/volumes/{volume}/backups/{backup_id}/restore",
    tag = "platform",
    operation_id = "restore_volume_backup",
    params(
        ("id" = ShortId, Path, description = "App id."),
        ("volume" = String, Path, description = "Volume name."),
        ("backup_id" = String, Path, description = "Backup id.")
    ),
    responses((status = 200, description = "The volume is restored."), NotFoundResponse, ErrorResponses)
)]
pub async fn restore_volume_backup(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path((id, volume, backup_id)): Path<(ShortId, String, String)>,
) -> Result<Json<()>, AppError> {
    let context = context(&state, &caller, id).await?;
    context
        .platform
        .restore_volume_backup(id, &volume, &backup_id)
        .await
        .map_err(platform_error)?;
    audit(
        &state,
        &caller,
        AuditAction::RestoreVolumeBackup,
        id,
        format!("restore volume {volume} from {backup_id}"),
    )
    .await;
    Ok(Json(()))
}

/// Deletes a stored volume snapshot.
#[utoipa::path(
    delete,
    path = "/{id}/volumes/{volume}/backups/{backup_id}",
    tag = "platform",
    operation_id = "delete_volume_backup",
    params(
        ("id" = ShortId, Path, description = "App id."),
        ("volume" = String, Path, description = "Volume name."),
        ("backup_id" = String, Path, description = "Backup id.")
    ),
    responses((status = 200, description = "The backup is deleted."), NotFoundResponse, ErrorResponses)
)]
pub async fn delete_volume_backup(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path((id, volume, backup_id)): Path<(ShortId, String, String)>,
) -> Result<Json<()>, AppError> {
    let context = context(&state, &caller, id).await?;
    context
        .platform
        .delete_volume_backup(id, &volume, &backup_id)
        .await
        .map_err(platform_error)?;
    audit(
        &state,
        &caller,
        AuditAction::DeleteVolumeBackup,
        id,
        format!("delete volume backup {volume}/{backup_id}"),
    )
    .await;
    Ok(Json(()))
}

/// Exports the entire volume content as a `.tar.gz` archive.
#[utoipa::path(
    get,
    path = "/{id}/volumes/{volume}/archive",
    tag = "platform",
    operation_id = "export_volume_archive",
    params(
        ("id" = ShortId, Path, description = "App id."),
        ("volume" = String, Path, description = "Volume name.")
    ),
    responses((status = 200, description = "The volume tar.gz archive.", content_type = "application/gzip", body = Vec<u8>), NotFoundResponse, ErrorResponses)
)]
pub async fn export_volume_archive(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path((id, volume)): Path<(ShortId, String)>,
) -> Result<impl IntoResponse, AppError> {
    let context = context(&state, &caller, id).await?;
    let file = context
        .platform
        .export_volume_archive(id, &volume)
        .await
        .map_err(platform_error)?;
    let filename = format!("{volume}-export.tar.gz");
    let kind = ("application/gzip", "volume-export.tar.gz");
    Ok(super::backups::file_response(file, kind, &filename))
}

/// Imports and extracts a `.tar.gz` or `.tar` archive into the volume.
#[utoipa::path(
    post,
    path = "/{id}/volumes/{volume}/archive",
    tag = "platform",
    operation_id = "import_volume_archive",
    params(
        ("id" = ShortId, Path, description = "App id."),
        ("volume" = String, Path, description = "Volume name.")
    ),
    request_body(content = Vec<u8>, content_type = "application/gzip", description = "The volume tar or tar.gz archive."),
    responses((status = 200, description = "The archive is extracted into the volume."), NotFoundResponse, ErrorResponses)
)]
pub async fn import_volume_archive(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path((id, volume)): Path<(ShortId, String)>,
    body: Body,
) -> Result<Json<()>, AppError> {
    let context = context(&state, &caller, id).await?;
    // The body streams to disk; the platform bounds it while it arrives.
    let size = context
        .platform
        .import_volume_archive(id, &volume, body.into_data_stream())
        .await
        .map_err(platform_error)?;
    audit(
        &state,
        &caller,
        AuditAction::ImportVolumeArchive,
        id,
        format!("import archive into volume {volume} ({size} bytes)"),
    )
    .await;
    Ok(Json(()))
}

/// The pieces that every handler needs: the checked platform, the app and its container.
struct FileContext {
    platform: Arc<crate::platform::Platform>,
    app: AppEntry,
}

async fn context(state: &AppState, caller: &Caller, id: ShortId) -> Result<FileContext, AppError> {
    let platform = state.platform(caller, Permission::Admin).await?;
    let app = platform.app(id).await.map_err(platform_error)?;
    Ok(FileContext { platform, app })
}

/// The volume that holds `path`, rejecting a path outside every mount. A write also needs a
/// mount that is not read-only.
fn check_path(app: &AppEntry, path: &str, write: bool) -> Result<VolumeMount, AppError> {
    let invalid = || {
        AppError::R3v3rs3(Error::InvalidFilePath {
            path: path.to_string(),
        })
    };
    let normalized = path.strip_prefix('/').ok_or_else(invalid)?;
    if normalized.split('/').any(|segment| segment == "..") {
        return Err(invalid());
    }
    let mount = app
        .spec
        .volumes
        .iter()
        .find(|mount| {
            let target = mount.target.as_str().trim_end_matches('/');
            normalized == target.trim_start_matches('/')
                || normalized.starts_with(&format!("{}/", target.trim_start_matches('/')))
        })
        .ok_or_else(invalid)?;
    if write && mount.read_only {
        return Err(AppError::R3v3rs3(Error::VolumeReadOnly {
            path: path.to_string(),
        }));
    }
    Ok(mount.clone())
}

/// Records a file or volume change of an app under the action of its operation.
async fn audit(
    state: &AppState,
    caller: &Caller,
    action: AuditAction,
    id: ShortId,
    summary: String,
) {
    let record = AuditRecord::new(action).id(id).summary(summary);
    state
        .record_audit(&caller.username, caller.client, record)
        .await;
}
