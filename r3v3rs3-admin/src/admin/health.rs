use super::AppState;
use crate::platform::PlatformHandle;
use crate::server::rpc::auth::{GetPlatform, GetSqlitePool};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use tracing::error;
use utoipa::ToSchema;

/// Status payload returned by orchestrator liveness and readiness probe endpoints.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ProbeResponse {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Liveness probe endpoint. Returns 200 OK if the admin process is running.
#[utoipa::path(
    get,
    path = "/healthz",
    tag = "health",
    operation_id = "healthz",
    security(()),
    responses(
        (status = 200, description = "The server process is alive.", body = ProbeResponse)
    )
)]
pub async fn healthz() -> Json<ProbeResponse> {
    Json(ProbeResponse {
        status: "ok".to_string(),
        message: None,
    })
}

/// Readiness probe endpoint. Checks if the server loop and database are ready to handle requests.
/// Anyone can call it, so the reason of a failure goes to the server log only.
#[utoipa::path(
    get,
    path = "/readyz",
    tag = "health",
    operation_id = "readyz",
    security(()),
    responses(
        (status = 200, description = "The server is ready to accept traffic.", body = ProbeResponse),
        (status = 503, description = "The server is not ready.", body = ProbeResponse)
    )
)]
pub async fn readyz(
    State(state): State<AppState>,
) -> Result<Json<ProbeResponse>, (StatusCode, Json<ProbeResponse>)> {
    check_readiness(&state).await.map(Json).map_err(|err| {
        error!("the server is not ready: {err}");
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ProbeResponse {
                status: "not_ready".to_string(),
                message: Some("The server is not ready.".to_string()),
            }),
        )
    })
}

/// Checks that the server loop answers, and that the platform it runs now did start.
async fn check_server_loop(state: &AppState) -> Result<(), String> {
    match tokio::time::timeout(
        std::time::Duration::from_secs(2),
        state.call_system(GetPlatform),
    )
    .await
    {
        Ok(Ok(platform)) if matches!(*platform, PlatformHandle::Failed) => {
            Err("the deployment platform did not start".to_string())
        }
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => Err(format!("server state error: {err}")),
        Err(_) => Err("server loop timeout".to_string()),
    }
}

/// Checks the database that the server and the platform share, also while the platform is off.
async fn check_storage(state: &AppState) -> Result<(), String> {
    let pool = state
        .call_system(GetSqlitePool)
        .await
        .map_err(|err| format!("server state error: {err}"))?;
    if let Some(pool) = *pool {
        // `SELECT 1` does not read the database file.
        sqlx::query("SELECT count(*) FROM sqlite_schema")
            .execute(&pool)
            .await
            .map(|_| ())
            .map_err(|err| format!("database error: {err}"))?;
    }
    Ok(())
}

async fn check_readiness(state: &AppState) -> Result<ProbeResponse, String> {
    check_server_loop(state).await?;
    check_storage(state).await?;
    Ok(ProbeResponse {
        status: "ready".to_string(),
        message: None,
    })
}
