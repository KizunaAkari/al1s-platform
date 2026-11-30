use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    AdminSessions, RequestId, admin, database_error, error_response, reply, require_admin,
    require_terminal,
};
use crate::device_paths::{Error, Observation, Store};
use crate::terminal_blobs::TerminalBlobs;

#[derive(Clone)]
struct Context {
    store: Store,
    auth: TerminalBlobs,
    admin: Arc<AdminSessions>,
}

pub(crate) fn device_path_routes(pool: PgPool, admin: Arc<AdminSessions>) -> Router {
    Router::new()
        .route("/api/v1/target-devices/{device_id}/paths", get(view))
        .route(
            "/api/v1/target-devices/{device_id}/paths/handoff",
            post(handoff),
        )
        .route("/api/v1/terminal/device-paths/observations", post(observe))
        .with_state(Context {
            store: Store::new(pool.clone()),
            auth: TerminalBlobs::new(pool),
            admin,
        })
}

fn operator(state: &Context, headers: &HeaderMap, write: Option<&Uri>) -> Result<(), Response> {
    if write.is_some_and(|uri| !state.admin.csrf(headers, uri)) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)?;
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(reply(
            StatusCode::FORBIDDEN,
            json!({"detail":"Operator context required"}),
        ));
    }
    Ok(())
}

fn result<T: Serialize>(value: Result<T, Error>, id: &RequestId) -> Response {
    match value {
        Ok(value) => reply(StatusCode::OK, json!(value)),
        Err(Error::Missing) => error_response(
            StatusCode::NOT_FOUND,
            "target_device_not_found",
            "Target Device not found",
            id,
        ),
        Err(Error::Conflict(code, message)) => {
            error_response(StatusCode::CONFLICT, code, message, id)
        }
        Err(Error::Database(error)) => database_error(error, id),
    }
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid device path request"}),
    )
}

async fn view(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    device: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, None) {
        return response;
    }
    let Ok(Path(device)) = device else {
        return invalid();
    };
    result(state.store.view(device).await, &id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Handoff {
    target_terminal_id: Uuid,
    expected_generation: i32,
}

async fn handoff(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    device: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Handoff>, JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, Some(&uri)) {
        return response;
    }
    let (Ok(Path(device)), Ok(Json(body))) = (device, body) else {
        return invalid();
    };
    if body.expected_generation < 1 {
        return invalid();
    }
    result(
        state
            .store
            .request(device, body.target_terminal_id, body.expected_generation)
            .await,
        &id,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    items: Vec<Observation>,
}

async fn observe(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    body: Result<Json<Batch>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !(1..=100).contains(&body.items.len())
        || body.items.iter().any(|item| {
            item.release_generation
                .is_some_and(|generation| generation < 1)
        })
    {
        return invalid();
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    result(
        state
            .store
            .observe(terminal, body.items)
            .await
            .map(|items| json!({"items":items})),
        &id,
    )
}
