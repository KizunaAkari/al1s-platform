use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::notifications::command_response;
use super::{AdminSessions, RequestId, admin, error_response, reply, require_admin};
use crate::bot_control::Alias;
use crate::component_operations::{Operations, Target, Upgrade};

#[derive(Clone)]
struct Routes {
    admin: Arc<AdminSessions>,
    ops: Operations,
}

pub(crate) fn component_operation_routes(admin: Arc<AdminSessions>, ops: Operations) -> Router {
    Router::new()
        .route("/api/v1/components/preflight", post(preflight))
        .route("/api/v1/components/upgrades", post(start))
        .route("/api/v1/components/operations", get(list))
        .route("/api/v1/components/operations/{identity}", get(operation))
        .route(
            "/api/v1/components/operations/{identity}/reconcile",
            post(reconcile),
        )
        .route(
            "/api/v1/components/internal/operations/{identity}",
            get(internal),
        )
        .with_state(Routes { admin, ops })
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid component operation request"}),
    )
}

fn require_write(state: &Routes, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

#[derive(Deserialize)]
struct PreflightInput {
    target: Target,
    release_id: Uuid,
}

async fn preflight(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<PreflightInput>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Json(input)) = body else {
        return invalid();
    };
    if !input.target.valid() {
        return invalid();
    }
    command_response(
        state.ops.preflight(input.target, input.release_id).await,
        StatusCode::OK,
        &id,
    )
}

async fn start(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<Upgrade>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Json(input)) = body else {
        return invalid();
    };
    if !input.valid() {
        return invalid();
    }
    command_response(state.ops.start(input).await, StatusCode::ACCEPTED, &id)
}

#[derive(Deserialize)]
struct OperationQuery {
    cursor: Option<Uuid>,
    limit: Option<i64>,
    bot_alias: Option<Alias>,
}

async fn list(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<OperationQuery>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(input)) = query else {
        return invalid();
    };
    let limit = input.limit.unwrap_or(25);
    if !(1..=25).contains(&limit) {
        return invalid();
    }
    command_response(
        state.ops.list(limit, input.cursor, input.bot_alias).await,
        StatusCode::OK,
        &id,
    )
}

async fn operation(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    identity: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(identity)) = identity else {
        return invalid();
    };
    command_response(state.ops.get(identity).await, StatusCode::OK, &id)
}

async fn reconcile(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    identity: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Path(identity)) = identity else {
        return invalid();
    };
    command_response(state.ops.reconcile(identity).await, StatusCode::OK, &id)
}

async fn internal(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    identity: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if !headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|credential| state.ops.authenticates(credential))
    {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_component_host",
            "Component executor credential is invalid",
            &id,
        );
    }
    let Ok(Path(identity)) = identity else {
        return invalid();
    };
    command_response(state.ops.internal(identity).await, StatusCode::OK, &id)
}
