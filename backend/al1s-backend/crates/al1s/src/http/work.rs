use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::terminals::correlation;
use super::{
    AdminSessions, RequestId, admin, database_error, error_response, no_store, reply, require_admin,
};
use crate::scheduler::control::{
    CreateTask, Error, Retry, Revision, ScheduleAction, Scope, Sort, Store,
};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/work_http.rs"]
mod tests;

#[derive(Clone)]
struct Context {
    store: Store,
    admin: Arc<AdminSessions>,
}

pub(crate) fn work_routes(pool: PgPool, admin: Arc<AdminSessions>) -> Router {
    Router::new()
        .route("/api/v1/tasks", get(history).post(create))
        .route("/api/v1/tasks/{task_id}", get(task).delete(delete_history))
        .route("/api/v1/tasks/{task_id}/cancel", post(cancel))
        .route("/api/v1/task-schedules", get(schedules))
        .route("/api/v1/task-schedules/{schedule_id}/pause", post(pause))
        .route("/api/v1/task-schedules/{schedule_id}/resume", post(resume))
        .route(
            "/api/v1/task-schedules/{schedule_id}/terminate",
            post(terminate),
        )
        .route(
            "/api/v1/task-schedules/{schedule_id}/revision",
            post(revise),
        )
        .route(
            "/api/v1/task-schedules/{schedule_id}/occurrences",
            get(occurrences),
        )
        .route("/api/v1/executions/{execution_id}", get(execution))
        .route(
            "/api/v1/executions/{execution_id}/redeliver-blocked-package",
            post(redeliver),
        )
        .route(
            "/api/v1/executions/{execution_id}/retry-original-snapshot",
            post(retry),
        )
        .with_state(Context {
            store: Store::new(pool),
            admin,
        })
}

pub(super) fn result<T: Serialize>(
    value: Result<T, Error>,
    status: StatusCode,
    id: &RequestId,
) -> Response {
    match value {
        Ok(_) if status == StatusCode::NO_CONTENT => no_store(status.into_response()),
        Ok(value) => no_store((status, Json(value)).into_response()),
        Err(Error::Invalid(code, message)) => {
            error_response(StatusCode::BAD_REQUEST, code, message, id)
        }
        Err(Error::Missing(code, message)) => {
            error_response(StatusCode::NOT_FOUND, code, message, id)
        }
        Err(Error::Conflict(code, message)) => {
            error_response(StatusCode::CONFLICT, code, message, id)
        }
        Err(Error::ConflictDetail(code, message)) => {
            error_response(StatusCode::CONFLICT, code, &message, id)
        }
        Err(Error::Database(error)) => database_error(error, id),
    }
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid scheduling request"}),
    )
}

fn require_write(state: &Context, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

#[derive(Deserialize)]
struct Version {
    expected_version: i32,
}

fn versioned(
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Version>, JsonRejection>,
) -> Option<(Uuid, i32)> {
    let (Ok(Path(id)), Ok(Json(body))) = (path, body) else {
        return None;
    };
    (body.expected_version >= 1).then_some((id, body.expected_version))
}

async fn cancel(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Version>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let Some((task, version)) = versioned(path, body) else {
        return invalid();
    };
    result(
        state
            .store
            .cancel_task(task, version, correlation(&id))
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn delete_history(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Version>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let Some((task, version)) = versioned(path, body) else {
        return invalid();
    };
    result(
        state
            .store
            .delete_history(task, version, correlation(&id))
            .await,
        StatusCode::NO_CONTENT,
        &id,
    )
}

async fn redeliver(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Version>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let Some((execution, version)) = versioned(path, body) else {
        return invalid();
    };
    result(
        state
            .store
            .redeliver(execution, version, correlation(&id))
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn retry(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Retry>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(execution)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if !(1..=128).contains(&body.idempotency_key.chars().count())
        || body
            .name
            .as_ref()
            .is_some_and(|name| !(1..=160).contains(&name.chars().count()))
    {
        return invalid();
    }
    result(
        state
            .store
            .retry_original(execution, body, correlation(&id))
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn apply_schedule(
    state: Context,
    id: RequestId,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Version>, JsonRejection>,
    action: ScheduleAction,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let Some((schedule, version)) = versioned(path, body) else {
        return invalid();
    };
    result(
        state
            .store
            .change_schedule(schedule, version, action, correlation(&id))
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn pause(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Version>, JsonRejection>,
) -> Response {
    apply_schedule(state, id, uri, headers, path, body, ScheduleAction::Pause).await
}

async fn resume(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Version>, JsonRejection>,
) -> Response {
    apply_schedule(state, id, uri, headers, path, body, ScheduleAction::Resume).await
}

async fn terminate(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Version>, JsonRejection>,
) -> Response {
    apply_schedule(
        state,
        id,
        uri,
        headers,
        path,
        body,
        ScheduleAction::Terminate,
    )
    .await
}

async fn revise(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Revision>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(schedule)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if body.expected_version < 1 || !(1..=32).contains(&body.daily_times.len()) {
        return invalid();
    }
    result(
        state.store.revise(schedule, body, correlation(&id)).await,
        StatusCode::OK,
        &id,
    )
}

async fn create(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<CreateTask>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !body.shape_valid() {
        return invalid();
    }
    result(
        state.store.create(body, correlation(&id)).await,
        StatusCode::CREATED,
        &id,
    )
}

#[derive(Deserialize)]
struct Page {
    cursor: Option<String>,
    #[serde(default = "default_limit")]
    limit: u8,
}
fn default_limit() -> u8 {
    50
}
impl Page {
    fn valid(&self) -> bool {
        (1..=100).contains(&self.limit)
    }
}

async fn history(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<Page>, QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return invalid();
    };
    if !query.valid() {
        return invalid();
    }
    result(
        state
            .store
            .history(query.cursor.as_deref(), query.limit)
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn task(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    task: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(task)) = task else {
        return invalid();
    };
    result(state.store.task(task).await, StatusCode::OK, &id)
}

#[derive(Deserialize)]
struct SchedulePage {
    cursor: Option<String>,
    #[serde(default = "default_limit")]
    limit: u8,
    #[serde(default)]
    sort: Sort,
}

async fn schedules(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<SchedulePage>, QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return invalid();
    };
    if !(1..=100).contains(&query.limit) {
        return invalid();
    }
    result(
        state
            .store
            .active_schedules(query.cursor.as_deref(), query.limit, query.sort)
            .await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Deserialize)]
struct OccurrencePage {
    cursor: Option<String>,
    #[serde(default = "default_limit")]
    limit: u8,
    #[serde(default)]
    scope: Scope,
}

async fn occurrences(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    schedule: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<OccurrencePage>, QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let (Ok(Path(schedule)), Ok(Query(query))) = (schedule, query) else {
        return invalid();
    };
    if !(1..=100).contains(&query.limit) {
        return invalid();
    }
    result(
        state
            .store
            .occurrences(schedule, query.cursor.as_deref(), query.limit, query.scope)
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn execution(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    execution: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(execution)) = execution else {
        return invalid();
    };
    result(state.store.execution(execution).await, StatusCode::OK, &id)
}
