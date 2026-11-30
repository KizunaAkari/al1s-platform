use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Router,
    body::to_bytes,
    extract::{Path, Request, State, rejection::PathRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::{AdminSessions, RequestId, admin, quick_tests::response, require_admin};
use crate::{maa_images, quick_tests::Error, storage::Storage};

const WORKER_FAILURE: Error = Error::maa(500, "image_operation_failed", "PNG operation failed");
const INVALID_ID: Error = Error::maa(422, "invalid_image_reference", "Invalid image reference");

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_images_http.rs"]
mod tests;

#[derive(Clone)]
struct Context {
    pool: PgPool,
    storage: Storage,
    admin: Arc<AdminSessions>,
    slots: Arc<Semaphore>,
    tasks: TaskTracker,
}

pub(crate) fn maa_image_routes(
    pool: PgPool,
    storage: Storage,
    admin: Arc<AdminSessions>,
    slots: Arc<Semaphore>,
    tasks: TaskTracker,
) -> Router {
    Router::new()
        .route("/api/v1/maa/scripts/{script_id}/images", post(upload))
        .route(
            "/api/v1/maa/scripts/{script_id}/versions/{version_id}/images/{blob_id}",
            get(read),
        )
        .with_state(Context {
            pool,
            storage,
            admin,
            slots,
            tasks,
        })
}

async fn upload(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    path: Result<Path<Uuid>, PathRejection>,
    request: Request,
) -> Response {
    if !state.admin.csrf(request.headers(), request.uri()) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(error) = require_admin(&state.admin, request.headers()) {
        return error;
    }
    let Ok(Path(script)) = path else {
        return response(&id, StatusCode::OK, Err(INVALID_ID));
    };
    let result = accept(state, script, request).await;
    response(&id, StatusCode::OK, result)
}

async fn accept(
    state: Context,
    script: Uuid,
    request: Request,
) -> Result<serde_json::Value, Error> {
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        != Some("image/png")
    {
        return Err(Error::maa(
            415,
            "unsupported_image_type",
            "Content-Type must be image/png",
        ));
    }
    let permit = state.slots.try_acquire_owned().map_err(|_| {
        Error::maa(
            429,
            "image_upload_busy",
            "Image uploads are busy; retry later",
        )
    })?;
    let body = tokio::time::timeout(
        Duration::from_secs(30),
        to_bytes(request.into_body(), maa_images::MAX_IMAGE_BYTES),
    )
    .await
    .map_err(|_| Error::maa(408, "image_upload_timeout", "Image upload timed out"))?
    .map_err(|_| Error::maa(413, "image_too_large", "PNG exceeds 16 MiB"))?;
    state
        .tasks
        .spawn(async move {
            let _permit = permit;
            maa_images::upload(&state.pool, &state.storage, script, body.into()).await
        })
        .await
        .map_err(|_| WORKER_FAILURE)?
}

async fn read(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path((script, version, blob))) = path else {
        return response(&id, StatusCode::OK, Err(INVALID_ID));
    };
    let Ok(permit) = state.slots.try_acquire_owned() else {
        return response(
            &id,
            StatusCode::OK,
            Err(Error::maa(
                429,
                "image_busy",
                "Image operations are busy; retry later",
            )),
        );
    };
    match state
        .tasks
        .spawn(async move {
            let _permit = permit;
            maa_images::read(&state.pool, &state.storage, script, version, blob).await
        })
        .await
    {
        Ok(Ok(body)) => image_response(body),
        Ok(Err(error)) => response(&id, StatusCode::OK, Err(error)),
        Err(_) => response(&id, StatusCode::OK, Err(WORKER_FAILURE)),
    }
}

fn image_response(body: Vec<u8>) -> Response {
    let mut result = body.into_response();
    result
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    result
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    result.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    result
}
