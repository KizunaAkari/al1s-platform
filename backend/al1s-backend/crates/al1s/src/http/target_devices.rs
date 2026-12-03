use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::{get, patch, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::terminals::{correlation, result};
use super::{AdminSessions, RequestId, admin, reply, require_admin};
use crate::target_devices::{AdbObservation, Discover, Mode, Store};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/target_device_pagination.rs"]
mod pagination_tests;

#[derive(Clone)]
struct Context {
    store: Store,
    admin: Arc<AdminSessions>,
}

pub(crate) fn target_device_routes(pool: PgPool, admin: Arc<AdminSessions>) -> Router {
    Router::new()
        .route("/api/v1/target-devices", get(list).post(create))
        .route("/api/v1/target-devices/adb-discoveries", get(discoveries))
        .route("/api/v1/target-devices/discoveries", post(discover))
        .route("/api/v1/target-devices/adb-observations", post(observe))
        .route(
            "/api/v1/target-devices/discoveries/{identifier_id}/connect",
            post(connect),
        )
        .route(
            "/api/v1/target-devices/{device_id}/identifiers/{identifier_id}/bind",
            post(bind),
        )
        .route("/api/v1/target-devices/{device_id}", get(view))
        .route(
            "/api/v1/target-devices/{device_id}/display-name",
            patch(rename),
        )
        .route("/api/v1/target-devices/{device_id}/mode", patch(mode))
        .with_state(Context {
            store: Store::new(pool),
            admin,
        })
}

fn operator(state: &Context, headers: &HeaderMap, write: Option<&Uri>) -> Result<(), Response> {
    if write.is_some_and(|uri| !state.admin.csrf(headers, uri)) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid target device request"}),
    )
}

fn authorization(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct Discoveries {
    terminal_id: Uuid,
    after_id: Option<Uuid>,
    #[serde(default = "default_limit", deserialize_with = "parse_limit")]
    limit: u8,
}

fn default_limit() -> u8 {
    50
}

fn parse_limit<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    match u8::deserialize(deserializer)? {
        limit @ 1..=100 => Ok(limit),
        _ => Err(serde::de::Error::custom("page limit out of range")),
    }
}

async fn discoveries(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<Discoveries>, QueryRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, None) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return invalid();
    };
    result(
        state
            .store
            .discoveries(query.terminal_id, query.after_id, query.limit)
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn discover(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    body: Result<Json<Discover>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !(1..=512).contains(&body.identifier.chars().count()) {
        return invalid();
    }
    result(
        state
            .store
            .discover(authorization(&headers), body, correlation(&id))
            .await,
        StatusCode::CREATED,
        &id,
    )
}

#[derive(Deserialize)]
struct Observations {
    items: Vec<AdbObservation>,
}

async fn observe(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    body: Result<Json<Observations>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !(1..=100).contains(&body.items.len()) {
        return invalid();
    }
    let value = state
        .store
        .observe_adb(authorization(&headers), body.items)
        .await
        .map(|n| json!({"updated":n}));
    result(value, StatusCode::OK, &id)
}

#[derive(Deserialize)]
struct Binding {
    expected_identifier_version: i32,
}

async fn bind(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
    body: Result<Json<Binding>, JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, Some(&uri)) {
        return response;
    }
    let (Ok(Path((device, identifier))), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if body.expected_identifier_version < 1 {
        return invalid();
    }
    result(
        state
            .store
            .bind(
                device,
                identifier,
                body.expected_identifier_version,
                correlation(&id),
            )
            .await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Deserialize)]
struct Connect {
    expected_identifier_version: i32,
    display_name: String,
}

async fn connect(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Connect>, JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, Some(&uri)) {
        return response;
    }
    let (Ok(Path(identifier)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if body.expected_identifier_version < 1
        || !(1..=120).contains(&body.display_name.chars().count())
    {
        return invalid();
    }
    result(
        state
            .store
            .connect(
                identifier,
                body.expected_identifier_version,
                &body.display_name,
                correlation(&id),
            )
            .await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Deserialize)]
struct Page {
    after_id: Option<Uuid>,
    #[serde(default = "default_limit", deserialize_with = "parse_limit")]
    limit: u8,
}

async fn list(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<Page>, QueryRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, None) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return invalid();
    };
    result(
        state.store.list(query.after_id, query.limit).await,
        StatusCode::OK,
        &id,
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
    result(state.store.view(device).await, StatusCode::OK, &id)
}

#[derive(Deserialize)]
struct Create {
    display_name: String,
}

async fn create(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    body: Result<Json<Create>, JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, Some(&uri)) {
        return response;
    }
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !(1..=120).contains(&body.display_name.chars().count()) {
        return invalid();
    }
    result(
        state
            .store
            .create(&body.display_name, correlation(&id))
            .await,
        StatusCode::CREATED,
        &id,
    )
}

#[derive(Deserialize)]
struct Rename {
    expected_version: i32,
    display_name: String,
}

async fn rename(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    device: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Rename>, JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, Some(&uri)) {
        return response;
    }
    let (Ok(Path(device)), Ok(Json(body))) = (device, body) else {
        return invalid();
    };
    if body.expected_version < 1 || body.display_name.is_empty() {
        return invalid();
    }
    result(
        state
            .store
            .rename(
                device,
                body.expected_version,
                &body.display_name,
                correlation(&id),
            )
            .await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Deserialize)]
struct SetMode {
    expected_version: i32,
    mode: Mode,
    managing_terminal_id: Option<Uuid>,
}

async fn mode(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    device: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<SetMode>, JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, Some(&uri)) {
        return response;
    }
    let (Ok(Path(device)), Ok(Json(body))) = (device, body) else {
        return invalid();
    };
    if body.expected_version < 1 {
        return invalid();
    }
    result(
        state
            .store
            .set_mode(
                device,
                body.expected_version,
                body.mode,
                body.managing_terminal_id,
                correlation(&id),
            )
            .await,
        StatusCode::OK,
        &id,
    )
}
