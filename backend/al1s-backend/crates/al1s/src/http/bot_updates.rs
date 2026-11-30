use std::sync::Arc;

use axum::{
    Extension, Router,
    extract::{
        Path, Query, State,
        rejection::{PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::notifications::command_response;
use super::{AdminSessions, RequestId, admin, reply, require_admin};
use crate::bot_control::Alias;
use crate::bot_updates::BotUpdates;

#[derive(Clone)]
struct Routes {
    admin: Arc<AdminSessions>,
    updates: BotUpdates,
}

pub(crate) fn bot_update_routes(admin: Arc<AdminSessions>, updates: BotUpdates) -> Router {
    Router::new()
        .route("/api/v1/bots/updates/{alias}", get(current))
        .route("/api/v1/bots/updates/{alias}/versions", get(versions))
        .route("/api/v1/bots/updates/qq/check", post(check))
        .route(
            "/api/v1/bots/updates/qq/candidates/{id}/prepare",
            post(prepare),
        )
        .with_state(Routes { admin, updates })
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid Bot update request"}),
    )
}

fn write(state: &Routes, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

async fn current(
    State(state): State<Routes>,
    headers: HeaderMap,
    path: Result<Path<Alias>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(alias)) = path else {
        return invalid();
    };
    match state.updates.current(alias).await {
        Some(row) => reply(StatusCode::OK, row),
        None => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail":"bot_version_unavailable"}),
        ),
    }
}

#[derive(Deserialize)]
struct Page {
    limit: Option<i64>,
    cursor: Option<Uuid>,
}

async fn versions(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Alias>, PathRejection>,
    query: Result<Query<Page>, QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let (Ok(Path(alias)), Ok(Query(page))) = (path, query) else {
        return invalid();
    };
    let limit = page.limit.unwrap_or(5);
    if !(1..=25).contains(&limit) {
        return invalid();
    }
    command_response(
        state.updates.versions(alias, limit, page.cursor).await,
        StatusCode::OK,
        &id,
    )
}

async fn check(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = write(&state, &headers, &uri) {
        return response;
    }
    command_response(state.updates.check_qq().await, StatusCode::OK, &id)
}

async fn prepare(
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
    let Some(revision) = headers.get(header::IF_MATCH) else {
        return invalid();
    };
    let Ok(revision) = revision.to_str() else {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"detail":"row_version_required"}),
        );
    };
    if revision.is_empty() || !revision.bytes().all(|value| value.is_ascii_digit()) {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"detail":"row_version_required"}),
        );
    }
    // The database version is an i32. An oversized decimal can never equal a draft revision.
    let revision = revision.parse().unwrap_or(0);
    command_response(
        state.updates.prepare_qq(release, revision).await,
        StatusCode::OK,
        &id,
    )
}
