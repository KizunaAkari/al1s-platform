use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{
        Path, State,
        rejection::{JsonRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use super::{AdminSessions, admin, no_store, reply, require_admin};
use crate::bot_control::{self, Alias, Command, Error, IdentitySave, Ops};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/bot_control_contract.rs"]
mod tests;

#[derive(Clone)]
struct StateData {
    admin: Arc<AdminSessions>,
    ops: Option<Ops>,
}

pub(crate) fn bot_control_routes(admin: Arc<AdminSessions>, ops: Option<Ops>) -> Router {
    Router::new()
        .route(
            "/api/v1/bots/containers/{alias}",
            get(container).post(command),
        )
        .route(
            "/api/v1/bots/qq/device-identity",
            get(identity).put(save_identity),
        )
        .with_state(StateData { admin, ops })
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid Bot control request"}),
    )
}

fn require_write(state: &StateData, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

fn result<T: Serialize>(response: Result<T, Error>) -> Response {
    match response {
        Ok(value) => no_store(Json(value).into_response()),
        Err(Error(status, code)) => reply(
            StatusCode::from_u16(status).expect("Bot control response status"),
            json!({"code":code}),
        ),
    }
}

fn not_configured() -> Response {
    reply(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"code":"bot_control_not_configured"}),
    )
}

async fn container(
    State(state): State<StateData>,
    headers: HeaderMap,
    path: Result<Path<Alias>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(alias)) = path else {
        return invalid();
    };
    let Some(ops) = state.ops else {
        return not_configured();
    };
    result(ops.container(alias, None).await)
}

async fn command(
    State(state): State<StateData>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Alias>, PathRejection>,
    body: Result<Json<Command>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(alias)), Ok(Json(command))) = (path, body) else {
        return invalid();
    };
    if !command.valid() {
        return invalid();
    }
    let Some(ops) = state.ops else {
        return not_configured();
    };
    result(ops.container(alias, Some(command)).await)
}

async fn identity(State(state): State<StateData>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Some(ops) = state.ops else {
        return not_configured();
    };
    result(ops.identity(None).await)
}

async fn save_identity(
    State(state): State<StateData>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<IdentitySave>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let Ok(Json(mut settings)) = body else {
        return invalid();
    };
    if !settings.normalize() {
        return invalid();
    }
    let revision = headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            if let Some(inner) = value.strip_prefix('"') {
                inner.strip_suffix('"')
            } else {
                Some(value)
            }
        })
        .filter(|value| bot_control::revision_valid(value));
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Uuid>().ok());
    let (Some(revision), Some(key)) = (revision, key) else {
        return invalid();
    };
    let Some(ops) = state.ops else {
        return not_configured();
    };
    result(ops.identity(Some((settings, revision, key))).await)
}
