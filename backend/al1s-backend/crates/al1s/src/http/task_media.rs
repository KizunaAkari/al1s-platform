use std::{fmt::Write, sync::Arc};

use axum::body::Body;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    AdminSessions, RequestId, admin, database_error, error_response, internal_error, no_store,
    reply, require_admin,
};
use crate::media::task::{Error, File, Source, Store};
use crate::storage::Storage;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/task_media_http.rs"]
mod tests;

#[derive(Clone)]
struct Context {
    store: Store,
    admin: Arc<AdminSessions>,
}

pub(crate) fn task_media_routes(
    pool: PgPool,
    storage: Storage,
    admin: Arc<AdminSessions>,
) -> Router {
    Router::new()
        .route("/api/v1/tasks/{task_id}/recordings", get(recordings))
        .route("/api/v1/tasks/{task_id}/details", get(details))
        .route(
            "/api/v1/tasks/{task_id}/attempts/{attempt_id}/screenshots/{artifact_id}",
            get(screenshot),
        )
        .route(
            "/api/v1/tasks/{task_id}/attempts/{attempt_id}/confirm-failure",
            post(confirm),
        )
        .route(
            "/api/v1/tasks/{task_id}/recordings/{artifact_id}",
            get(recording_range).head(recording_head),
        )
        .route(
            "/api/v1/tasks/{task_id}/recordings/{artifact_id}/download",
            get(recording_download),
        )
        .with_state(Context {
            store: Store::new(pool, storage),
            admin,
        })
}

fn operator(state: &Context, headers: &HeaderMap) -> Result<(), Response> {
    require_admin(&state.admin, headers)?;
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(reply(
            StatusCode::FORBIDDEN,
            json!({"detail":"Operator context required"}),
        ));
    }
    Ok(())
}

pub(super) fn failure(error: Error, id: &RequestId) -> Response {
    match error {
        Error::Missing(code, message) => error_response(StatusCode::NOT_FOUND, code, message, id),
        Error::Invalid(code, message) => error_response(StatusCode::BAD_REQUEST, code, message, id),
        Error::Conflict(code, message) => error_response(StatusCode::CONFLICT, code, message, id),
        Error::Database(error) => database_error(error, id),
        Error::Transfer => internal_error(id),
    }
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid task media request"}),
    )
}

fn encoded_name(name: &str) -> String {
    let name: String = name
        .chars()
        .take(200)
        .map(|c| {
            if c.is_ascii_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    quote_name(&name)
}

pub(super) fn quote_name(name: &str) -> String {
    let mut quoted = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            quoted.push(char::from(byte));
        } else {
            write!(quoted, "%{byte:02X}").expect("writing to String");
        }
    }
    quoted
}

fn file_response(
    body: Body,
    status: StatusCode,
    item: &File,
    video: bool,
    length: Option<i64>,
    id: &RequestId,
) -> Response {
    let fallback = if video { "recording.mp4" } else { "screenshot" };
    let media = if video {
        "video/mp4"
    } else {
        "application/octet-stream"
    };
    let mut response = axum::http::Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, media)
        .header(
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename={fallback}; filename*=UTF-8''{}",
                encoded_name(&item.file_name)
            ),
        )
        .header("x-content-sha256", &item.sha256)
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff");
    if video {
        response = response
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, format!("\"sha256:{}\"", item.sha256));
    }
    if let Some(length) = length {
        response = response.header(header::CONTENT_LENGTH, length);
    }
    response.body(body).unwrap_or_else(|_| internal_error(id))
}

#[derive(Deserialize)]
struct Page {
    cursor: Option<Uuid>,
    limit: Option<u8>,
}

async fn recordings(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<Page>, QueryRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers) {
        return error;
    }
    let (Ok(Path(task)), Ok(Query(query))) = (path, query) else {
        return invalid();
    };
    let limit = query.limit.unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return invalid();
    }
    match state.store.recordings(task, query.cursor, limit).await {
        Ok(page) => no_store(Json(page).into_response()),
        Err(error) => failure(error, &id),
    }
}

async fn recording_head(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers) {
        return error;
    }
    let Ok(Path((task, artifact))) = path else {
        return invalid();
    };
    match state
        .store
        .metadata(Source::Recording { task, artifact })
        .await
    {
        Ok(item) => file_response(
            Body::empty(),
            StatusCode::OK,
            &item,
            true,
            Some(item.size_bytes),
            &id,
        ),
        Err(error) => failure(error, &id),
    }
}

async fn recording_range(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers) {
        return error;
    }
    let Ok(Path((task, artifact))) = path else {
        return invalid();
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= 80)
        .and_then(super::terminal_blobs::parse_range);
    let Some((start, end)) = range else {
        return failure(
            Error::Invalid(
                "recording_range_required",
                "Explicit bytes=start-end required",
            ),
            &id,
        );
    };
    match state
        .store
        .range(Source::Recording { task, artifact }, start, end)
        .await
    {
        Ok((item, bytes)) => {
            let mut response = file_response(
                Body::from(bytes),
                StatusCode::PARTIAL_CONTENT,
                &item,
                true,
                Some(end - start + 1),
                &id,
            );
            if response.status() == StatusCode::PARTIAL_CONTENT {
                response.headers_mut().insert(
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes {start}-{end}/{}", item.size_bytes))
                        .expect("numeric range"),
                );
            }
            response
        }
        Err(error) => failure(error, &id),
    }
}

async fn recording_download(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers) {
        return error;
    }
    let Ok(Path((task, artifact))) = path else {
        return invalid();
    };
    let source = Source::Recording { task, artifact };
    let item = match state.store.metadata(source).await {
        Ok(item) => item,
        Err(error) => return failure(error, &id),
    };
    let mut response = file_response(
        Body::empty(),
        StatusCode::OK,
        &item,
        true,
        Some(item.size_bytes),
        &id,
    );
    if response.status() == StatusCode::OK {
        *response.body_mut() = Body::from_stream(state.store.stream(source, item));
    }
    response
}

#[derive(Deserialize)]
struct DetailQuery {
    cursor: Option<Uuid>,
    execution_id: Option<Uuid>,
}

async fn details(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<DetailQuery>, QueryRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers) {
        return error;
    }
    let (Ok(Path(task)), Ok(Query(query))) = (path, query) else {
        return invalid();
    };
    match state
        .store
        .details(task, query.cursor, query.execution_id)
        .await
    {
        Ok(data) => reply(StatusCode::OK, data),
        Err(error) => failure(error, &id),
    }
}

#[derive(Deserialize)]
struct ScreenshotQuery {
    preview: Option<String>,
}

async fn screenshot(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid, Uuid)>, PathRejection>,
    query: Result<Query<ScreenshotQuery>, QueryRejection>,
) -> Response {
    if let Err(error) = operator(&state, &headers) {
        return error;
    }
    let (Ok(Path((task, attempt, artifact))), Ok(Query(query))) = (path, query) else {
        return invalid();
    };
    let preview = match query
        .preview
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("1" | "on" | "t" | "true" | "y" | "yes") => true,
        None | Some("0" | "off" | "f" | "false" | "n" | "no") => false,
        _ => return invalid(),
    };
    let source = Source::Screenshot {
        task,
        attempt,
        artifact,
        preview,
    };
    let item = match state.store.metadata(source).await {
        Ok(item) => item,
        Err(error) => return failure(error, &id),
    };
    // The fixed-length encoder drops the body after the last advertised byte,
    // before polling EOF. A receipted download needs the EOF poll.
    let length = preview.then_some(item.size_bytes);
    let mut response = file_response(Body::empty(), StatusCode::OK, &item, false, length, &id);
    if response.status() == StatusCode::OK {
        *response.body_mut() = Body::from_stream(state.store.stream(source, item));
    }
    response
}

async fn confirm(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if !state.admin.csrf(&headers, &uri) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(error) = operator(&state, &headers) {
        return error;
    }
    let Ok(Path((task, attempt))) = path else {
        return invalid();
    };
    match state.store.confirm(task, attempt).await {
        Ok(()) => no_store(StatusCode::NO_CONTENT.into_response()),
        Err(error) => failure(error, &id),
    }
}
