use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{
        Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use uuid::Uuid;

use super::component_releases::parse_range;
use super::notifications::command_response;
use super::{AdminSessions, RequestId, admin, no_store, reply, require_admin};
use crate::notification::ApiError;
use crate::terminal_maintenance::{
    Cancel, Command, RecoveryInput, TerminalMaintenance, valid_deployment,
};

#[derive(Clone)]
struct Routes {
    admin: Arc<AdminSessions>,
    maintenance: TerminalMaintenance,
}

pub(crate) fn terminal_maintenance_routes(
    admin: Arc<AdminSessions>,
    maintenance: TerminalMaintenance,
) -> Router {
    Router::new()
        .route(
            "/api/v1/terminals/{terminal}/maintenance/health",
            get(health),
        )
        .route("/api/v1/terminals/{terminal}/maintenance/logs", get(logs))
        .route(
            "/api/v1/terminals/{terminal}/maintenance/impact",
            get(impact),
        )
        .route(
            "/api/v1/terminals/{terminal}/maintenance/commands",
            get(latest).post(restart),
        )
        .route(
            "/api/v1/terminals/{terminal}/maintenance/commands/{id}",
            get(command),
        )
        .route(
            "/api/v1/terminals/{terminal}/maintenance/cancel",
            post(cancel),
        )
        .route(
            "/api/v1/terminals/{terminal}/maintenance/upgrades",
            post(upgrade),
        )
        .route(
            "/api/v1/terminals/{terminal}/maintenance/recovery",
            post(recover),
        )
        .route(
            "/api/v1/terminal/host-upgrades/{terminal}/releases/{release}",
            get(manifest),
        )
        .route(
            "/api/v1/terminal/host-upgrades/{terminal}/releases/{release}/content",
            get(content),
        )
        .with_state(Routes { admin, maintenance })
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid terminal maintenance request"}),
    )
}

fn write(state: &Routes, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

async fn health(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(terminal)) = path else {
        return invalid();
    };
    let result = async {
        state.maintenance.require_linux(terminal).await?;
        Ok(json!(state.maintenance.health(terminal).await?))
    }
    .await;
    command_response(result, StatusCode::OK, &id)
}

async fn logs(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(terminal)) = path else {
        return invalid();
    };
    command_response(state.maintenance.logs(terminal).await, StatusCode::OK, &id)
}

async fn impact(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(terminal)) = path else {
        return invalid();
    };
    command_response(
        state.maintenance.impact(terminal).await,
        StatusCode::OK,
        &id,
    )
}

async fn latest(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(terminal)) = path else {
        return invalid();
    };
    command_response(
        state.maintenance.latest(terminal).await,
        StatusCode::OK,
        &id,
    )
}

async fn command(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path((terminal, identity))) = path else {
        return invalid();
    };
    let result = async {
        state.maintenance.require_linux(terminal).await?;
        Ok(state.maintenance.get(terminal, identity).await?.wire())
    }
    .await;
    command_response(result, StatusCode::OK, &id)
}

async fn restart(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Command>, JsonRejection>,
) -> Response {
    if let Err(response) = write(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(terminal)), Ok(Json(command))) = (path, body) else {
        return invalid();
    };
    if !command.valid(false) {
        return invalid();
    }
    command_response(
        state
            .maintenance
            .submit(terminal, command)
            .await
            .map(|record| record.wire()),
        StatusCode::ACCEPTED,
        &id,
    )
}

async fn upgrade(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Command>, JsonRejection>,
) -> Response {
    if let Err(response) = write(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(terminal)), Ok(Json(command))) = (path, body) else {
        return invalid();
    };
    if !command.valid(true) {
        return invalid();
    }
    command_response(
        state
            .maintenance
            .submit(terminal, command)
            .await
            .map(|record| record.wire()),
        StatusCode::ACCEPTED,
        &id,
    )
}

async fn cancel(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Cancel>, JsonRejection>,
) -> Response {
    if let Err(response) = write(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(terminal)), Ok(Json(input))) = (path, body) else {
        return invalid();
    };
    if input.version < 1 {
        return invalid();
    }
    command_response(
        state.maintenance.cancel(terminal, input).await,
        StatusCode::OK,
        &id,
    )
}

async fn recover(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RecoveryInput>, JsonRejection>,
) -> Response {
    if let Err(response) = write(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(terminal)), Ok(Json(input))) = (path, body) else {
        return invalid();
    };
    if !valid_deployment(&input.deployment_id) {
        return invalid();
    }
    command_response(
        state
            .maintenance
            .recover(terminal, input)
            .await
            .map(|value| json!(value)),
        StatusCode::OK,
        &id,
    )
}

async fn manifest(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    let Ok(Path((terminal, release))) = path else {
        return invalid();
    };
    let result = async {
        state
            .maintenance
            .authorize_host(terminal, bearer(&headers))
            .await?;
        Ok(state
            .maintenance
            .releases
            .published(release)
            .await?
            .0
            .wire())
    }
    .await;
    command_response(result, StatusCode::OK, &id)
}

async fn content(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    let Ok(Path((terminal, release))) = path else {
        return invalid();
    };
    let result = async {
        state
            .maintenance
            .authorize_host(terminal, bearer(&headers))
            .await?;
        let (start, end) = headers
            .get(header::RANGE)
            .filter(|value| value.len() <= 64)
            .and_then(|_| parse_range(&headers))
            .ok_or(ApiError::Invalid(
                "release_range_required",
                "A bounded byte range is required",
            ))?;
        let (content, size, sha) = state
            .maintenance
            .releases
            .read_range(release, start, end)
            .await?;
        Ok(no_store(
            (
                StatusCode::PARTIAL_CONTENT,
                [
                    (header::CONTENT_TYPE, "application/x-tar".to_owned()),
                    (header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}")),
                    (header::ETAG, format!("\"sha256:{sha}\"")),
                    (header::ACCEPT_RANGES, "bytes".to_owned()),
                ],
                content,
            )
                .into_response(),
        ))
    }
    .await;
    match result {
        Ok(response) => response,
        Err(error) => command_response(Err(error), StatusCode::OK, &id),
    }
}

fn bearer(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}
