use std::{sync::Arc, time::Duration};

use axum::body::to_bytes;
use axum::extract::{
    Path, Query, Request, State,
    rejection::{JsonRejection, PathRejection, QueryRejection},
};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::{
    AdminSessions, RequestId, admin, database_error, error_response, internal_error, no_store,
    reply, require_admin,
};
use super::{terminals::correlation, work};
use crate::{
    lineup::{self, Catalog, ImageError, labels, records, submission, uploads, workspace},
    maa_images::MAX_IMAGE_BYTES,
    storage::Storage,
};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/lineup_http.rs"]
mod tests;

#[derive(Clone)]
struct Context {
    pool: PgPool,
    storage: Storage,
    admin: Arc<AdminSessions>,
    catalog: Arc<Catalog>,
    image_slots: Arc<Semaphore>,
    request_tasks: TaskTracker,
}

pub(crate) fn lineup_routes(
    pool: PgPool,
    storage: Storage,
    admin: Arc<AdminSessions>,
    catalog: Arc<Catalog>,
    image_slots: Arc<Semaphore>,
    request_tasks: TaskTracker,
) -> Router {
    Router::new()
        .route("/api/v1/lineup/catalog", get(catalog_route))
        .route("/api/v1/lineup/terminals", get(terminals))
        .route("/api/v1/lineup/tasks", post(submit_task))
        .route("/api/v1/lineup/tasks/{task_id}", get(task_workspace))
        .route("/api/v1/lineup/tasks/{task_id}/retry", post(retry_task))
        .route("/api/v1/lineup/annotation-tasks", get(annotation_tasks))
        .route("/api/v1/lineup/records", get(record_page).post(upload))
        .route("/api/v1/lineup/records/query", post(query_records))
        .route("/api/v1/lineup/records/{record_id}", get(record_detail))
        .route("/api/v1/lineup/records/{record_id}/run", post(run_record))
        .route(
            "/api/v1/lineup/records/{record_id}/annotation",
            get(annotation).put(save_annotation),
        )
        .route(
            "/api/v1/lineup/records/{record_id}/annotation/export",
            get(export_annotation),
        )
        .route("/api/v1/lineup/records/{record_id}/review", put(review))
        .route("/api/v1/lineup/records/{record_id}/image", get(image))
        .route(
            "/api/v1/lineup/records/{record_id}/portrait/{student_id}",
            get(portrait),
        )
        .with_state(Context {
            pool,
            storage,
            admin,
            catalog,
            image_slots,
            request_tasks,
        })
}

const RECORD_NOT_FOUND: &str = "lineup_not_found";
const RECORD_NOT_FOUND_MESSAGE: &str = "Lineup not found";

fn require_write(state: &Context, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

fn invalid_submission() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid Lineup submission"}),
    )
}

async fn submit_task(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<submission::Submit>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Json(input)) = body else {
        return invalid_submission();
    };
    if !(1..=submission::MAX_BATCH_SIZE).contains(&input.record_ids.len()) {
        return invalid_submission();
    }
    let result = submission::submit(&state.pool, &state.catalog, input, correlation(&id)).await;
    work::result(
        result.map(|task| json!({"task_id":task})),
        StatusCode::CREATED,
        &id,
    )
}

async fn retry_task(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<submission::Retry>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let (Ok(Path(task)), Ok(Json(input))) = (path, body) else {
        return invalid_submission();
    };
    let result =
        submission::retry(&state.pool, &state.catalog, task, input, correlation(&id)).await;
    work::result(
        result.map(|task| json!({"task_id":task})),
        StatusCode::CREATED,
        &id,
    )
}

async fn run_record(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<submission::Run>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let (Ok(Path(record)), Ok(Json(input))) = (path, body) else {
        return invalid_submission();
    };
    work::result(
        submission::run(&state.pool, &state.catalog, record, input, correlation(&id)).await,
        StatusCode::OK,
        &id,
    )
}

fn record_missing(id: &RequestId) -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        RECORD_NOT_FOUND,
        RECORD_NOT_FOUND_MESSAGE,
        id,
    )
}

fn invalid_label_request() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid Lineup label request"}),
    )
}

fn label_error(error: labels::Error, id: &RequestId) -> Response {
    match error {
        labels::Error::Missing => record_missing(id),
        labels::Error::Invalid(code, msg) => error_response(StatusCode::BAD_REQUEST, code, msg, id),
        labels::Error::Conflict(code, msg) => error_response(StatusCode::CONFLICT, code, msg, id),
        labels::Error::Database(error) => database_error(error, id),
        labels::Error::Image(error) => image_error(error, id),
        labels::Error::Archive => internal_error(id),
    }
}

#[derive(Deserialize)]
struct AnnotationScope {
    task_id: Option<Uuid>,
}

async fn annotation(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<AnnotationScope>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(record)), Ok(Query(scope))) = (path, query) else {
        return invalid_label_request();
    };
    match records::detail(&state.pool, &state.catalog, record).await {
        Ok(Some(detail)) => {
            if scope
                .task_id
                .is_some_and(|task| detail["task_id"] != json!(task))
            {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "lineup_task_mismatch",
                    "图片不属于所选任务",
                    &request,
                );
            }
            reply(StatusCode::OK, detail)
        }
        Ok(None) => record_missing(&request),
        Err(error) => database_error(error, &request),
    }
}

async fn save_annotation(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<labels::SaveAnnotation>, JsonRejection>,
) -> Response {
    if !state.admin.csrf(&headers, &uri) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(record)), Ok(Json(label))) = (path, body) else {
        return invalid_label_request();
    };
    if !label.valid_shape() {
        return invalid_label_request();
    }
    match labels::save(&state.pool, &state.catalog, record, label).await {
        Ok(detail) => reply(StatusCode::OK, detail),
        Err(error) => label_error(error, &request),
    }
}

async fn review(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<labels::Review>, JsonRejection>,
) -> Response {
    if !state.admin.csrf(&headers, &uri) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(record)), Ok(Json(review))) = (path, body) else {
        return invalid_label_request();
    };
    if review.expected_version < 1 {
        return invalid_label_request();
    }
    match labels::review(&state.pool, &state.catalog, record, review).await {
        Ok(detail) => reply(StatusCode::OK, detail),
        Err(error) => label_error(error, &request),
    }
}

async fn export_annotation(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(record)) = path else {
        return invalid_label_request();
    };
    match labels::export(&state.pool, &state.catalog, &state.storage, record).await {
        Ok(bytes) => no_store(
            (
                [
                    (header::CONTENT_TYPE, "application/zip".to_owned()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"annotation-{record}.zip\""),
                    ),
                ],
                bytes,
            )
                .into_response(),
        ),
        Err(error) => label_error(error, &request),
    }
}

#[derive(Deserialize)]
struct RecordCursor {
    cursor: Option<Uuid>,
}

#[derive(Deserialize)]
struct TaskPage {
    #[serde(default)]
    after: i32,
    #[serde(default)]
    category: workspace::Category,
}

async fn task_workspace(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<TaskPage>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(task)), Ok(Query(page))) = (path, query) else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Lineup task page"}),
        );
    };
    if !(0..=200).contains(&page.after) {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Lineup task page"}),
        );
    }
    match workspace::task(&state.pool, &state.catalog, task, page.after, page.category).await {
        Ok(Some(page)) => reply(StatusCode::OK, page),
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            "lineup_task_not_found",
            "Lineup Task not found",
            &request,
        ),
        Err(error) => database_error(error, &request),
    }
}

async fn annotation_tasks(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<RecordCursor>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(query)) = query else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Lineup task cursor"}),
        );
    };
    match workspace::annotation_tasks(&state.pool, query.cursor).await {
        Ok(page) => reply(StatusCode::OK, page),
        Err(error) => database_error(error, &request),
    }
}

async fn record_page(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<RecordCursor>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(query)) = query else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Lineup record cursor"}),
        );
    };
    match records::page(&state.pool, &state.catalog, query.cursor).await {
        Ok(Some(page)) => reply(StatusCode::OK, page),
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            "lineup_cursor_not_found",
            "Lineup Cursor not found",
            &request,
        ),
        Err(error) => database_error(error, &request),
    }
}

async fn record_detail(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(record)) = path else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Lineup record reference"}),
        );
    };
    match records::detail(&state.pool, &state.catalog, record).await {
        Ok(Some(detail)) => reply(StatusCode::OK, detail),
        Ok(None) => record_missing(&request),
        Err(error) => database_error(error, &request),
    }
}

#[derive(Deserialize)]
struct BatchRecords {
    record_ids: Vec<Uuid>,
}

async fn query_records(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<BatchRecords>, JsonRejection>,
) -> Response {
    if !state.admin.csrf(&headers, &uri) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Json(body)) = body else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Lineup record query"}),
        );
    };
    if !(1..=100).contains(&body.record_ids.len()) {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Lineup record query"}),
        );
    }
    match records::batch(&state.pool, &state.catalog, body.record_ids).await {
        Ok(batch) => reply(StatusCode::OK, batch),
        Err(error) => database_error(error, &request),
    }
}

#[derive(Deserialize)]
struct UploadQuery {
    name: Option<String>,
}

async fn upload(
    State(state): State<Context>,
    Extension(request_id): Extension<RequestId>,
    query: Result<Query<UploadQuery>, QueryRejection>,
    request: Request,
) -> Response {
    if !state.admin.csrf(request.headers(), request.uri()) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(error) = require_admin(&state.admin, request.headers()) {
        return error;
    }
    let Ok(Query(UploadQuery { name })) = query else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": "Invalid Lineup image name"}),
        );
    };
    let name = name.unwrap_or_default();
    if name.chars().count() > 160 {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": "Invalid Lineup image name"}),
        );
    }
    let result = accept_upload(state, request, name).await;
    match result {
        Ok(record) => reply(StatusCode::CREATED, record),
        Err(uploads::Error::Invalid(code, message)) => {
            error_response(StatusCode::BAD_REQUEST, code, message, &request_id)
        }
        Err(uploads::Error::Database(error)) => database_error(error, &request_id),
        Err(uploads::Error::Storage | uploads::Error::Worker) => internal_error(&request_id),
    }
}

async fn accept_upload(
    state: Context,
    request: Request,
    name: String,
) -> Result<serde_json::Value, uploads::Error> {
    let media = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|raw| raw.to_str().ok())
        .and_then(|raw| raw.split(';').next());
    if !matches!(media, Some("image/png" | "image/jpeg")) {
        return Err(uploads::Error::Invalid(
            "lineup_image_type",
            "仅支持 PNG/JPEG 图片",
        ));
    }
    let permit = state
        .image_slots
        .try_acquire_owned()
        .map_err(|_| uploads::Error::Invalid("lineup_upload_busy", "图片处理中。请稍后再试"))?;
    let body = tokio::time::timeout(
        Duration::from_secs(30),
        to_bytes(request.into_body(), MAX_IMAGE_BYTES),
    )
    .await
    .map_err(|_| uploads::Error::Invalid("lineup_upload_timeout", "图片上传超时。请重试"))?
    .map_err(|_| uploads::SIZE)?;
    state
        .request_tasks
        .spawn(async move {
            let _permit = permit;
            uploads::upload(
                &state.pool,
                &state.storage,
                &state.catalog.version,
                &name,
                body.into(),
            )
            .await
        })
        .await
        .map_err(|_| uploads::Error::Worker)?
}

async fn image(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(record)) = path else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Lineup image reference"}),
        );
    };
    match lineup::read_image(&state.pool, &state.storage, record).await {
        Ok(bytes) => no_store(([(header::CONTENT_TYPE, "image/png")], bytes).into_response()),
        Err(error) => image_error(error, &request),
    }
}

fn image_error(error: ImageError, request: &RequestId) -> Response {
    let (status, code, message) = match error {
        ImageError::RecordMissing => return record_missing(request),
        ImageError::ImageMissing => (
            StatusCode::NOT_FOUND,
            "lineup_image_not_found",
            "Lineup Image not found",
        ),
        ImageError::InvalidImage => (
            StatusCode::BAD_REQUEST,
            "lineup_image_invalid",
            "原图格式无效",
        ),
        ImageError::Integrity => (
            StatusCode::BAD_REQUEST,
            "lineup_image_integrity",
            "原图校验失败",
        ),
        ImageError::Database(error) => return database_error(error, request),
        ImageError::Storage => return internal_error(request),
    };
    error_response(status, code, message, request)
}

async fn catalog_route(State(state): State<Context>, headers: HeaderMap) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    no_store(Json(&*state.catalog).into_response())
}

async fn terminals(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    match lineup::terminals(&state.pool).await {
        Ok(items) => reply(StatusCode::OK, json!({"items": items})),
        Err(error) => database_error(error, &request),
    }
}

async fn portrait(
    State(state): State<Context>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, i64)>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path((record, student))) = path else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Lineup portrait reference"}),
        );
    };
    match lineup::record_exists(&state.pool, record).await {
        Ok(true) => (),
        Ok(false) => return record_missing(&request),
        Err(error) => return database_error(error, &request),
    }
    if !state.catalog.has_student(student) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "lineup_student_invalid",
            "学生 ID 无效",
            &request,
        );
    }
    let file = state.catalog.portrait_file(student);
    match tokio::fs::read(file).await {
        Ok(bytes) => no_store(([(header::CONTENT_TYPE, "image/webp")], bytes).into_response()),
        Err(_) => internal_error(&request),
    }
}
