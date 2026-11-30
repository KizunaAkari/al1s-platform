use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    body::to_bytes,
    extract::{
        Path, Query, Request, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use super::{
    AdminSessions, RequestId, admin, maa_catalog::write_key, quick_tests::response, reply,
    require_admin, terminals::correlation,
};
use crate::{
    maa_archive::{Selection, export, imports, submission},
    quick_tests::Error,
    storage::Storage,
};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_archive_http.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_archive_execution.rs"]
mod execution_tests;

#[derive(Clone)]
struct Context {
    pool: PgPool,
    storage: Storage,
    admin: Arc<AdminSessions>,
    export_slot: Arc<Semaphore>,
    upload_slot: Arc<Semaphore>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
}

pub(crate) fn maa_archive_routes(
    pool: PgPool,
    storage: Storage,
    admin: Arc<AdminSessions>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
) -> Router {
    Router::new()
        .route(
            "/api/v1/maa/strategies/{strategy_id}/archive",
            get(strategy),
        )
        .route(
            "/api/v1/maa/scripts/{script_id}/versions/{version_id}/archive",
            get(script),
        )
        .route("/api/v1/maa/imports/{batch_id}", get(import_batch))
        .route(
            "/api/v1/maa/imports/{batch_id}/operation",
            get(import_operation),
        )
        .route("/api/v1/maa/imports/{batch_id}/items", get(import_items))
        .route("/api/v1/maa/imports/{batch_id}/cancel", post(cancel_import))
        .route("/api/v1/maa/imports", post(import_stored))
        .route("/api/v1/maa/imports/upload", post(import_upload))
        .route("/api/v1/maa/imports/operations", post(import_submit))
        .with_state(Context {
            pool,
            storage,
            admin,
            export_slot: Arc::new(Semaphore::new(1)),
            upload_slot: Arc::new(Semaphore::new(1)),
            tasks,
            shutdown,
        })
}

async fn import_stored(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    input: Result<Json<submission::StoredRequest>, JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let Ok(Json(input)) = input else {
        return invalid_batch();
    };
    let pool = state.pool.clone();
    let storage = state.storage.clone();
    let key = key.to_owned();
    let correlation = correlation(&id);
    let shutdown = state.shutdown;
    let result = state
        .tasks
        .spawn(async move {
            submission::stored(&pool, &storage, input, &key, correlation, &shutdown).await
        })
        .await;
    match result {
        Ok(Ok(stored)) => replayed(
            reply(
                StatusCode::from_u16(stored.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                stored.body,
            ),
            stored.replayed,
        ),
        Ok(Err(error)) => response(&id, StatusCode::OK, Err(error)),
        Err(_) => response(&id, StatusCode::OK, Err(worker_error())),
    }
}

async fn import_upload(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    request: Request,
) -> Response {
    upload_reply(state, id, request, false).await
}

async fn import_submit(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    request: Request,
) -> Response {
    upload_reply(state, id, request, true).await
}

async fn upload_reply(
    state: Context,
    id: RequestId,
    request: Request,
    asynchronous: bool,
) -> Response {
    let headers = request.headers();
    if !state.admin.csrf(headers, request.uri()) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(error) = require_admin(&state.admin, headers) {
        return error;
    }
    let result = accept_upload(state, request, asynchronous).await;
    match result {
        Ok(reply) => reply,
        Err(error) => response(&id, StatusCode::OK, Err(error)),
    }
}

async fn accept_upload(
    state: Context,
    request: Request,
    asynchronous: bool,
) -> Result<Response, Error> {
    let selection = request
        .headers()
        .get("x-al1s-import-selection")
        .map(|header| {
            header.to_str().map_err(|_| {
                Error::maa(422, "archive_selection_invalid", "Invalid import selection")
            })
        })
        .transpose()?;
    let selection = submission::upload_selection(selection)?;
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        != Some("application/zip")
    {
        return Err(Error::maa(
            415,
            "archive_upload_type",
            "Content-Type must be application/zip",
        ));
    }
    let permit = state.upload_slot.try_acquire_owned().map_err(|_| {
        Error::maa(
            429,
            "archive_upload_busy",
            if asynchronous {
                "An import is still executing"
            } else {
                "An archive is being imported; retry later"
            },
        )
    })?;
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        to_bytes(request.into_body(), submission::MAX_UPLOAD_BYTES),
    )
    .await
    .map_err(|_| Error::maa(408, "archive_upload_timeout", "Archive upload timed out"))?
    .map_err(|_| Error::maa(413, "archive_upload_size", "Archive exceeds 32 MiB"))?;
    let accepted = submission::upload(&state.pool, body, selection).await?;
    let id = accepted.id;
    let replay = accepted.replayed();
    let operation = if asynchronous {
        Some(imports::operation(&state.pool, id).await)
    } else {
        None
    };
    let pool = state.pool.clone();
    let work = state.tasks.spawn(async move {
        let _permit = permit;
        accepted
            .finish(&pool, &state.storage, Uuid::new_v4(), &state.shutdown)
            .await
    });
    if let Some(operation) = operation {
        let mut reply = reply(StatusCode::ACCEPTED, operation?);
        reply.headers_mut().insert(
            header::LOCATION,
            HeaderValue::from_str(&format!("/api/v1/maa/imports/{id}/operation"))
                .expect("import UUID is a valid location"),
        );
        return Ok(reply);
    }
    work.await.map_err(|_| worker_error())??;
    Ok(replayed(
        reply(
            if replay {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            },
            imports::batch(&state.pool, id).await?,
        ),
        replay,
    ))
}

fn worker_error() -> Error {
    Error::maa(
        500,
        "archive_import_failed",
        "Archive import failed before any script was published",
    )
}

fn replayed(mut response: Response, is_replay: bool) -> Response {
    response.headers_mut().insert(
        "idempotency-replayed",
        HeaderValue::from_static(if is_replay { "true" } else { "false" }),
    );
    response
}

#[derive(Deserialize)]
struct CancelImport {
    row_version: i64,
}

async fn cancel_import(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<CancelImport>, JsonRejection>,
) -> Response {
    if !state.admin.csrf(&headers, &uri) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(batch)), Ok(Json(body))) = (path, body) else {
        return invalid_batch();
    };
    if body.row_version < 1 {
        return invalid_batch();
    }
    response(
        &id,
        StatusCode::OK,
        imports::cancel(&state.pool, batch, body.row_version).await,
    )
}

async fn import_batch(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(batch)) = path else {
        return invalid_batch();
    };
    response(
        &id,
        StatusCode::OK,
        imports::batch(&state.pool, batch).await,
    )
}

async fn import_operation(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(batch)) = path else {
        return invalid_batch();
    };
    response(
        &id,
        StatusCode::OK,
        imports::operation(&state.pool, batch).await,
    )
}

#[derive(Deserialize)]
struct ItemPage {
    after_ordinal: Option<i64>,
    limit: Option<u8>,
}

async fn import_items(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<ItemPage>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(batch)), Ok(Query(query))) = (path, query) else {
        return invalid_batch();
    };
    let limit = query.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) || query.after_ordinal.is_some_and(|ordinal| ordinal < 1) {
        return invalid_batch();
    }
    response(
        &id,
        StatusCode::OK,
        imports::items(&state.pool, batch, query.after_ordinal, limit).await,
    )
}

fn invalid_batch() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid import batch request"}),
    )
}

async fn strategy(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(strategy)) = path else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid strategy ID"}),
        );
    };
    archive_reply(
        &state,
        &id,
        Selection::Strategy(strategy),
        format!("maa-strategy-{strategy}.zip"),
    )
    .await
}

async fn script(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path((script, version))) = path else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid script version ID"}),
        );
    };
    archive_reply(
        &state,
        &id,
        Selection::Script {
            id: script,
            version,
        },
        format!("maa-{script}-{version}.zip"),
    )
    .await
}

async fn archive_reply(
    state: &Context,
    id: &RequestId,
    selection: Selection,
    filename: String,
) -> Response {
    let Ok(permit) = state.export_slot.clone().try_acquire_owned() else {
        return response(
            id,
            StatusCode::OK,
            Err(Error::maa(
                429,
                "archive_busy",
                "An export is in progress; retry later",
            )),
        );
    };
    match export(&state.pool, &state.storage, selection, permit).await {
        Err(error) => response(id, StatusCode::OK, Err(error)),
        Ok(body) => archive_response(body, &filename),
    }
}

fn archive_response(body: Vec<u8>, filename: &str) -> Response {
    let mut reply = body.into_response();
    let headers = reply.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .expect("filename contains only UUIDs and fixed ASCII tokens"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    reply
}
