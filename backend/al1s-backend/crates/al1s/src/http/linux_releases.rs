use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::notifications::command_response;
use super::{AdminSessions, RequestId, admin, reply, require_admin};
use crate::linux_releases::{Input, LinuxReleases};

#[derive(Clone)]
struct Routes {
    admin: Arc<AdminSessions>,
    releases: LinuxReleases,
}

pub(crate) fn linux_release_routes(admin: Arc<AdminSessions>, releases: LinuxReleases) -> Router {
    Router::new()
        .route("/api/v1/releases/linux", get(list).post(create))
        .route("/api/v1/releases/linux/{id}", get(detail))
        .route("/api/v1/releases/linux/{id}/upload", post(upload))
        .route("/api/v1/releases/linux/{id}/publish", post(publish))
        .with_state(Routes { admin, releases })
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid Linux release request"}),
    )
}

fn write(state: &Routes, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

#[derive(Deserialize)]
struct Page {
    offset: Option<i64>,
    limit: Option<i64>,
}

async fn list(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<Page>, QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Query(page)) = query else {
        return invalid();
    };
    let offset = page.offset.unwrap_or(0);
    let limit = page.limit.unwrap_or(25);
    if !(0..=100_000).contains(&offset) || !(1..=100).contains(&limit) {
        return invalid();
    }
    command_response(
        state.releases.list(offset, limit).await,
        StatusCode::OK,
        &id,
    )
}

async fn detail(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(release)) = path else {
        return invalid();
    };
    command_response(
        state.releases.get(release).await.map(|row| row.wire()),
        StatusCode::OK,
        &id,
    )
}

async fn create(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Input>, JsonRejection>,
) -> Response {
    if let Err(response) = write(&state, &headers, &uri) {
        return response;
    }
    let Ok(Json(input)) = body else {
        return invalid();
    };
    if !input.valid() {
        return invalid();
    }
    command_response(state.releases.create(input).await, StatusCode::CREATED, &id)
}

async fn upload(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = write(&state, &headers, &uri) {
        return response;
    }
    let Ok(Path(release)) = path else {
        return invalid();
    };
    command_response(state.releases.upload(release).await, StatusCode::OK, &id)
}

#[derive(Deserialize)]
struct Publish {
    row_version: i32,
}

async fn publish(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Publish>, JsonRejection>,
) -> Response {
    if let Err(response) = write(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(release)), Ok(Json(input))) = (path, body) else {
        return invalid();
    };
    if input.row_version < 1 {
        return invalid();
    }
    command_response(
        state.releases.enqueue(release, input.row_version).await,
        StatusCode::ACCEPTED,
        &id,
    )
}
