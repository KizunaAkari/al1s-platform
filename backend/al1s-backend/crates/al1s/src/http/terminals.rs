use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    AdminSessions, RequestId, admin, database_error, error_response, internal_error, no_store,
    reply, require_admin,
};
use crate::terminals::{
    Error, GrantRequest, Heartbeat, PublishCapability, Registration, SetupFacts, Store,
};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/terminal_http.rs"]
mod terminal_http_tests;

#[derive(Clone)]
struct Context {
    store: Store,
    admin: Arc<AdminSessions>,
}

pub(crate) fn terminal_routes(pool: PgPool, admin: Arc<AdminSessions>) -> Router {
    Router::new()
        .route("/api/v1/terminal/identity", get(identity))
        .route("/api/v1/terminal/setup-checks/pending", get(setup_pending))
        .route(
            "/api/v1/terminal/setup-checks/{check_id}/claim",
            post(setup_claim),
        )
        .route(
            "/api/v1/terminal/setup-checks/{check_id}/complete",
            post(setup_complete),
        )
        .route("/api/v1/terminals", get(list))
        .route(
            "/api/v1/terminals/{terminal_id}/setup-check",
            get(setup_latest).post(setup_request),
        )
        .route("/api/v1/terminals/registration-grants", post(grant))
        .route("/api/v1/terminals/register", post(register))
        .route("/api/v1/terminals/{terminal_id}/heartbeat", post(heartbeat))
        .route(
            "/api/v1/terminals/{terminal_id}/capability-profiles",
            post(publish),
        )
        .route(
            "/api/v1/terminals/{terminal_id}/capability-profile",
            get(capability),
        )
        .route(
            "/api/v1/terminals/{terminal_id}/display-name",
            patch(rename),
        )
        .route(
            "/api/v1/terminals/{terminal_id}/credentials/rotate",
            post(rotate),
        )
        .route("/api/v1/terminals/{terminal_id}", delete(remove))
        .with_state(Context {
            store: Store::new(pool),
            admin,
        })
}

fn authorization(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

fn operator(state: &Context, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

pub(super) fn correlation(id: &RequestId) -> Uuid {
    id.0.to_str()
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(Uuid::nil())
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid terminal request"}),
    )
}

pub(super) fn result<T: Serialize>(
    value: Result<T, Error>,
    status: StatusCode,
    id: &RequestId,
) -> Response {
    match value {
        Ok(_) if status == StatusCode::NO_CONTENT => no_store(status.into_response()),
        Ok(value) => no_store((status, Json(value)).into_response()),
        Err(Error::Authentication(code, message)) => {
            error_response(StatusCode::UNAUTHORIZED, code, message, id)
        }
        Err(Error::Invalid(code, message)) => {
            error_response(StatusCode::BAD_REQUEST, code, message, id)
        }
        Err(Error::Missing(code, message)) => {
            error_response(StatusCode::NOT_FOUND, code, message, id)
        }
        Err(Error::Conflict(code, message)) => {
            error_response(StatusCode::CONFLICT, code, message, id)
        }
        Err(Error::Database(error)) => database_error(error, id),
        Err(Error::Internal) => internal_error(id),
    }
}

fn length(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.chars().count())
}

async fn identity(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    result(
        state.store.identity(authorization(&headers)).await,
        StatusCode::OK,
        &id,
    )
}

async fn setup_pending(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let value = async {
        let terminal = state
            .store
            .identity(authorization(&headers))
            .await?
            .terminal_id;
        Ok(json!({"check":state.store.request_setup(terminal,false).await?}))
    }
    .await;
    result(value, StatusCode::OK, &id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    instance_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Complete {
    instance_id: Uuid,
    facts: SetupFacts,
}

async fn setup_claim(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    request: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Claim>, JsonRejection>,
) -> Response {
    let (Ok(Path(request)), Ok(Json(body))) = (request, body) else {
        return invalid();
    };
    let value = async {
        let terminal = state
            .store
            .identity(authorization(&headers))
            .await?
            .terminal_id;
        state
            .store
            .claim_setup(terminal, request, body.instance_id)
            .await
    }
    .await;
    result(value, StatusCode::OK, &id)
}

async fn setup_complete(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    request: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Complete>, JsonRejection>,
) -> Response {
    let (Ok(Path(request)), Ok(Json(body))) = (request, body) else {
        return invalid();
    };
    let value = async {
        let terminal = state
            .store
            .identity(authorization(&headers))
            .await?
            .terminal_id;
        state
            .store
            .complete_setup(terminal, request, body.instance_id, body.facts)
            .await
    }
    .await;
    result(value, StatusCode::OK, &id)
}

fn setup_operator(
    state: &Context,
    headers: &HeaderMap,
    write: Option<&Uri>,
) -> Result<(), Response> {
    if let Some(uri) = write {
        operator(state, headers, uri)?;
    } else {
        require_admin(&state.admin, headers)?;
    }
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(reply(
            StatusCode::FORBIDDEN,
            json!({"detail":"Operator context required"}),
        ));
    }
    Ok(())
}

async fn setup_request(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    terminal: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = setup_operator(&state, &headers, Some(&uri)) {
        return response;
    }
    let Ok(Path(terminal)) = terminal else {
        return invalid();
    };
    result(
        state.store.request_setup(terminal, true).await,
        StatusCode::OK,
        &id,
    )
}

async fn setup_latest(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    terminal: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = setup_operator(&state, &headers, None) {
        return response;
    }
    let Ok(Path(terminal)) = terminal else {
        return invalid();
    };
    result(
        state.store.latest_setup(terminal).await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Deserialize)]
struct Page {
    after_id: Option<Uuid>,
    limit: Option<u8>,
}

async fn list(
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
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return invalid();
    }
    result(
        state.store.list(query.after_id, limit).await,
        StatusCode::OK,
        &id,
    )
}

async fn grant(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    body: Result<Json<GrantRequest>, JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, &uri) {
        return response;
    }
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !(60..=86400).contains(&body.ttl_seconds) {
        return invalid();
    }
    result(
        state.store.issue_grant(body, correlation(&id)).await,
        StatusCode::CREATED,
        &id,
    )
}

async fn register(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    body: Result<Json<Registration>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !(20..=512).contains(&body.registration_code.chars().count())
        || !length(&body.display_name, 120)
        || !length(&body.agent_version, 64)
    {
        return invalid();
    }
    result(
        state.store.register(body, correlation(&id)).await,
        StatusCode::CREATED,
        &id,
    )
}

async fn heartbeat(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    terminal: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
    body: Result<Json<Heartbeat>, JsonRejection>,
) -> Response {
    let (Ok(Path(terminal)), Ok(Json(body))) = (terminal, body) else {
        return invalid();
    };
    if body.expected_version < 1
        || !length(&body.agent_version, 64)
        || body
            .storage
            .as_ref()
            .is_some_and(|storage| !storage.valid())
    {
        return invalid();
    }
    result(
        state
            .store
            .heartbeat(terminal, authorization(&headers), body, correlation(&id))
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn publish(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    terminal: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
    body: Result<Json<PublishCapability>, JsonRejection>,
) -> Response {
    let (Ok(Path(terminal)), Ok(Json(body))) = (terminal, body) else {
        return invalid();
    };
    if body.revision < 1 || !body.manifest.valid() {
        return invalid();
    }
    result(
        state
            .store
            .publish(terminal, authorization(&headers), body, correlation(&id))
            .await,
        StatusCode::CREATED,
        &id,
    )
}

async fn capability(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    terminal: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Path(terminal)) = terminal else {
        return invalid();
    };
    result(state.store.capability(terminal).await, StatusCode::OK, &id)
}

#[derive(Deserialize)]
struct Rename {
    display_name: String,
    expected_name_version: i32,
}

async fn rename(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    terminal: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
    uri: Uri,
    body: Result<Json<Rename>, JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(terminal)), Ok(Json(body))) = (terminal, body) else {
        return invalid();
    };
    if body.expected_name_version < 0 || !length(&body.display_name, 512) {
        return invalid();
    }
    result(
        state
            .store
            .rename(
                terminal,
                body.expected_name_version,
                &body.display_name,
                correlation(&id),
            )
            .await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Deserialize)]
struct Version {
    expected_version: i32,
}

async fn rotate(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    terminal: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
    body: Result<Json<Version>, JsonRejection>,
) -> Response {
    let (Ok(Path(terminal)), Ok(Json(body))) = (terminal, body) else {
        return invalid();
    };
    if body.expected_version < 1 {
        return invalid();
    }
    result(
        state
            .store
            .rotate(
                terminal,
                authorization(&headers),
                body.expected_version,
                correlation(&id),
            )
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn remove(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    terminal: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
    uri: Uri,
    body: Result<Json<Version>, JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(terminal)), Ok(Json(body))) = (terminal, body) else {
        return invalid();
    };
    if body.expected_version < 1 {
        return invalid();
    }
    result(
        state
            .store
            .delete(terminal, body.expected_version, correlation(&id))
            .await,
        StatusCode::NO_CONTENT,
        &id,
    )
}
