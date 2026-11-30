use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use serde::Serialize;
use sqlx::PgPool;

use super::{AdminSessions, RequestId, admin, database_error, no_store, require_admin};
use crate::maintenance;

#[derive(Clone)]
struct MaintenanceState {
    admin: Arc<AdminSessions>,
    pool: PgPool,
}

pub(crate) fn maintenance_routes(admin: Arc<AdminSessions>, pool: PgPool) -> Router {
    Router::new()
        .route("/api/v1/system/maintenance/messaging", get(messaging))
        .route("/api/v1/system/maintenance/storage", get(storage))
        .route(
            "/api/v1/system/maintenance/storage/cleanup",
            get(latest_cleanup).post(request_cleanup),
        )
        .with_state(MaintenanceState { admin, pool })
}

async fn messaging(
    State(state): State<MaintenanceState>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    result(maintenance::messaging(&state.pool).await, id)
}

async fn storage(
    State(state): State<MaintenanceState>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    result(maintenance::storage(&state.pool).await, id)
}

async fn latest_cleanup(
    State(state): State<MaintenanceState>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    result(maintenance::latest_cleanup(&state.pool).await, id)
}

async fn request_cleanup(
    State(state): State<MaintenanceState>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if !state.admin.csrf(&headers, &uri) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    result(maintenance::request_cleanup(&state.pool).await, id)
}

fn result(value: Result<impl Serialize, sqlx::Error>, id: RequestId) -> Response {
    match value {
        Ok(value) => no_store(axum::Json(value).into_response()),
        Err(error) => database_error(error, &id),
    }
}
