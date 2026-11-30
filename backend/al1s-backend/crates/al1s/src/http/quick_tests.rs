use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::task_media::{failure, quote_name};
use super::terminals::correlation;
use super::{
    AdminSessions, RequestId, admin, database_error, internal_error, no_store, reply,
    require_admin, require_terminal,
};
use crate::media::task::{Source, Store as Media};
use crate::quick_tests::{Error, EventInput, Issue, ResultInput, StaticInput, Store};
use crate::storage::Storage;
use crate::terminal_blobs::TerminalBlobs;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_quick_http.rs"]
mod tests;

#[derive(Clone)]
struct Context {
    store: Store,
    media: Media,
    auth: TerminalBlobs,
    admin: Arc<AdminSessions>,
}

pub(crate) fn quick_test_routes(
    pool: PgPool,
    storage: Storage,
    admin: Arc<AdminSessions>,
) -> Router {
    Router::new()
        .route("/api/v1/maa/scripts/{script_id}/static-check",post(static_check))
        .route(
            "/api/v1/maa/scripts/{script_id}/quick-test-definition",
            post(issue),
        )
        .route(
            "/api/v1/maa/scripts/{script_id}/quick-test-results",
            post(result),
        )
        .route(
            "/api/v1/maa/scripts/{script_id}/quick-tests/{session_id}",
            get(detail),
        )
        .route(
            "/api/v1/maa/scripts/{script_id}/quick-tests/{session_id}/stop",
            post(stop),
        )
        .route(
            "/api/v1/maa/scripts/{script_id}/quick-tests/{session_id}/events",
            get(events),
        )
        .route("/api/v1/maa/scripts/{script_id}/quick-tests/{session_id}/screenshots",get(images))
        .route("/api/v1/maa/scripts/{script_id}/quick-tests/{session_id}/screenshots/{artifact_id}/download",get(image))
        .route("/api/v1/terminal/quick-tests", get(pending))
        .route(
            "/api/v1/terminal/quick-tests/{session_id}/claim",
            post(claim),
        )
        .route(
            "/api/v1/terminal/quick-tests/{session_id}/control",
            get(control),
        )
        .route(
            "/api/v1/terminal/quick-tests/{session_id}/events",
            post(add_events),
        )
        .with_state(Context {
            store: Store::new(pool.clone()),
            media:Media::new(pool.clone(),storage),
            auth: TerminalBlobs::new(pool),
            admin,
        })
}

fn operator(state: &Context, headers: &HeaderMap, uri: Option<&Uri>) -> Result<(), Response> {
    if uri.is_some_and(|uri| !state.admin.csrf(headers, uri)) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

pub(super) fn response(
    id: &RequestId,
    status: StatusCode,
    result: Result<Value, Error>,
) -> Response {
    match result {
        Ok(value) => reply(status, value),
        Err(Error::Database(error)) => database_error(error, id),
        Err(Error::Detailed {
            status,
            code,
            message,
            context,
        }) => {
            let Ok(status) = StatusCode::from_u16(status) else {
                return internal_error(id);
            };
            reply(
                status,
                json!({"code":code,"message":message,"context":context,
                "request_id":id.0.to_str().unwrap_or("unknown")}),
            )
        }
        Err(Error::Domain {
            status,
            code,
            message,
            context,
        }) => {
            let Ok(status) = StatusCode::from_u16(status) else {
                return internal_error(id);
            };
            let mut payload = json!({"code":code,"message":message,"request_id":id.0.to_str().unwrap_or("unknown")});
            if context {
                payload["context"] = json!({});
            }
            reply(status, payload)
        }
    }
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid quick-test request"}),
    )
}

fn key(headers: &HeaderMap) -> Option<&str> {
    headers.get("idempotency-key")?.to_str().ok()
}

async fn static_check(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<StaticInput>, JsonRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers, Some(&uri)) {
        return error;
    }
    let (Ok(Path(script)), Ok(Json(body)), Some(key)) = (path, body, key(&headers)) else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state
            .store
            .static_check(script, body, key, correlation(&id))
            .await,
    )
}

async fn issue(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Issue>, JsonRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers, Some(&uri)) {
        return error;
    }
    let (Ok(Path(script)), Ok(Json(body)), Some(key)) = (path, body, key(&headers)) else {
        return invalid();
    };
    if !(60..=14_400).contains(&body.ttl_seconds)
        || body.step_number.is_some_and(|n| !(1..=1000).contains(&n))
    {
        return invalid();
    }
    response(
        &id,
        StatusCode::CREATED,
        state.store.issue(script, body, key).await,
    )
}

async fn result(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<ResultInput>, JsonRejection>,
) -> Response {
    let (Ok(Path(script)), Ok(Json(body)), Some(key)) = (path, body, key(&headers)) else {
        return invalid();
    };
    if !body.shape_valid() {
        return invalid();
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(id) => id,
        Err(error) => return error,
    };
    response(
        &id,
        StatusCode::OK,
        state
            .store
            .result(script, terminal, body, key, correlation(&id))
            .await,
    )
}

async fn detail(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers, None) {
        return error;
    }
    let Ok(Path((script, session))) = path else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.detail(script, session).await,
    )
}

async fn stop(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers, Some(&uri)) {
        return error;
    }
    let Ok(Path((script, session))) = path else {
        return invalid();
    };
    response(&id, StatusCode::OK, state.store.stop(script, session).await)
}

#[derive(Deserialize)]
struct EventPage {
    after: Option<i32>,
    limit: Option<u8>,
}

async fn events(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
    page: Result<Query<EventPage>, QueryRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers, None) {
        return error;
    }
    let (Ok(Path((script, session))), Ok(Query(page))) = (path, page) else {
        return invalid();
    };
    let (after, limit) = (page.after.unwrap_or(0), page.limit.unwrap_or(50));
    if !(0..=1000).contains(&after) || !(1..=100).contains(&limit) {
        return invalid();
    }
    response(
        &id,
        StatusCode::OK,
        state.store.events(script, session, after, limit).await,
    )
}

#[derive(Deserialize)]
struct TerminalPage {
    limit: Option<u8>,
}

async fn pending(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    page: Result<Query<TerminalPage>, QueryRejection>,
) -> Response {
    let Ok(Query(page)) = page else {
        return invalid();
    };
    let limit = page.limit.unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return invalid();
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(id) => id,
        Err(error) => return error,
    };
    response(
        &id,
        StatusCode::OK,
        state.store.pending(terminal, limit).await,
    )
}

async fn claim(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let Ok(Path(session)) = path else {
        return invalid();
    };
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(id) => id,
        Err(error) => return error,
    };
    response(
        &id,
        StatusCode::OK,
        state.store.claim(session, terminal).await,
    )
}

async fn control(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let Ok(Path(session)) = path else {
        return invalid();
    };
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(id) => id,
        Err(error) => return error,
    };
    response(
        &id,
        StatusCode::OK,
        state.store.control(session, terminal).await,
    )
}

#[derive(Deserialize)]
struct EventBatch {
    items: Vec<EventInput>,
}

async fn add_events(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<EventBatch>, JsonRejection>,
) -> Response {
    let (Ok(Path(session)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if !(1..=50).contains(&body.items.len())
        || body.items.iter().any(|event| {
            !(1..=1000).contains(&event.sequence)
                || event.step_number.is_some_and(|n| !(1..=1000).contains(&n))
                || event
                    .code
                    .as_ref()
                    .is_some_and(|value| value.chars().count() > 100)
        })
    {
        return invalid();
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(id) => id,
        Err(error) => return error,
    };
    response(
        &id,
        StatusCode::OK,
        state.store.add_events(session, terminal, body.items).await,
    )
}

#[derive(Deserialize)]
struct MediaPage {
    cursor: Option<Uuid>,
    limit: Option<i64>,
}

async fn images(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
    page: Result<Query<MediaPage>, QueryRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers, None) {
        return error;
    }
    let (Ok(Path((script, session))), Ok(Query(page))) = (path, page) else {
        return invalid();
    };
    if let Err(error) = state.store.has_script_session(script, session).await {
        return response(&id, StatusCode::OK, Err(error));
    }
    let limit = page.limit.unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return failure(
            crate::media::task::Error::Invalid("invalid_recording_limit", "Limit must be 1 to 50"),
            &id,
        );
    }
    match state
        .media
        .quick_test_images(session, page.cursor, limit as u8)
        .await
    {
        Ok(items) => no_store(Json(items).into_response()),
        Err(error) => failure(error, &id),
    }
}

async fn image(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers, None) {
        return error;
    }
    let Ok(Path((script, session, artifact))) = path else {
        return invalid();
    };
    if let Err(error) = state.store.has_script_session(script, session).await {
        return response(&id, StatusCode::OK, Err(error));
    }
    let source = Source::QuickTest { session, artifact };
    let item = match state.media.metadata(source).await {
        Ok(item) => item,
        Err(error) => return failure(error, &id),
    };
    axum::http::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename*=UTF-8''{}",
                quote_name(&item.file_name)
            ),
        )
        .header(header::CONTENT_LENGTH, item.size_bytes)
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .header("x-content-sha256", &item.sha256)
        .body(Body::from_stream(state.media.stream(source, item)))
        .unwrap_or_else(|_| internal_error(&id))
}
