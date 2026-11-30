use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    AdminSessions, RequestId, admin, error_response, no_store, notifications::command_response,
    reply, require_admin, terminals::correlation,
};
use crate::{
    bot_services::{
        self as bots, config,
        history::{self, History},
        runtime::{self, Network},
        workers,
    },
    notification::enqueue,
    page_cursor,
    secret_cipher::SecretCipher,
};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/bot_services_http.rs"]
mod tests;

#[derive(Clone)]
struct Context {
    pool: PgPool,
    admin: Arc<AdminSessions>,
    cipher: Arc<SecretCipher>,
    network: Network,
}

pub(crate) fn bot_service_routes(
    pool: PgPool,
    admin: Arc<AdminSessions>,
    cipher: Arc<SecretCipher>,
    network: Network,
) -> Router {
    Router::new()
        .route("/api/v1/bots/services", get(list).post(create))
        .route("/api/v1/bots/services/{service_id}", get(service))
        .route(
            "/api/v1/bots/services/{service_id}/runtime-status",
            get(runtime_status),
        )
        .route(
            "/api/v1/bots/services/{service_id}/probe",
            post(gateway_probe),
        )
        .route("/api/v1/bots/native-ui", get(native_ui))
        .route(
            "/api/v1/bots/discord/application-id",
            post(discord_identity),
        )
        .route(
            "/api/v1/bots/services/{service_id}/config-versions/{config_version_id}",
            get(configuration),
        )
        .route(
            "/api/v1/bots/services/{service_id}/config-applications",
            get(applications),
        )
        .route(
            "/api/v1/bots/services/{service_id}/health-reports",
            get(health),
        )
        .route(
            "/api/v1/bots/services/{service_id}/registration-grants",
            post(grant),
        )
        .route("/api/v1/bots/workers/register", post(register))
        .route(
            "/api/v1/bots/services/{service_id}/config-versions",
            post(submit_configuration),
        )
        .route("/api/v1/bots/worker/config", get(worker_configuration))
        .route(
            "/api/v1/bots/worker/config-applications/{application_id}/result",
            post(settle_configuration),
        )
        .route(
            "/api/v1/bots/services/{service_id}/credentials/rotate",
            post(rotate),
        )
        .route("/api/v1/bots/services/{service_id}/disable", post(disable))
        .route("/api/v1/bots/worker/heartbeat", post(heartbeat))
        .with_state(Context {
            pool,
            admin,
            cipher,
            network,
        })
}

async fn runtime_status(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(service)) = path else {
        return invalid();
    };
    command_response(
        runtime::status_for(&state.pool, &state.cipher, &state.network, service).await,
        StatusCode::OK,
        &id,
    )
}

async fn gateway_probe(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &uri, &headers) {
        return error;
    }
    let Ok(Path(service)) = path else {
        return invalid();
    };
    command_response(
        runtime::probe(&state.pool, &state.cipher, &state.network, service).await,
        StatusCode::OK,
        &id,
    )
}

async fn native_ui(State(state): State<Context>, headers: HeaderMap) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    reply(StatusCode::OK, json!({"url":state.network.native_ui}))
}

#[derive(Deserialize)]
struct DiscordIdentity {
    token: String,
}

async fn discord_identity(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<DiscordIdentity>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &uri, &headers) {
        return error;
    }
    let Ok(Json(body)) = body else {
        return invalid();
    };
    command_response(
        state.network.discord_application_id(&body.token).await,
        StatusCode::OK,
        &id,
    )
}

fn bearer(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

fn idempotency_key(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("Idempotency-Key")
        .and_then(|value| value.to_str().ok())
        .filter(|v| (1..=128).contains(&v.chars().count()))
}

async fn submit_configuration(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<config::Submit>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &uri, &headers) {
        return error;
    }
    let (Ok(Path(service)), Ok(Json(body)), Some(key)) = (path, body, idempotency_key(&headers))
    else {
        return invalid();
    };
    if body
        .secret
        .as_ref()
        .is_some_and(|value| value.chars().count() > 4096)
    {
        return invalid();
    }
    let expected = match expected(&headers, &id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let ids = (
        enqueue::resource_id("bot-config-version", key),
        enqueue::resource_id("bot-config-application", key),
    );
    let result = config::submit(
        &state.pool,
        &state.cipher,
        service,
        expected,
        ids,
        body,
        correlation(&id),
    )
    .await;
    let version = result
        .as_ref()
        .ok()
        .and_then(|value| value["service"]["row_version"].as_i64());
    let mut response = command_response(result, StatusCode::CREATED, &id);
    if let Some(version) = version {
        revision(&mut response, version);
    }
    response
}

async fn worker_configuration(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    match config::pending(&state.pool, &state.cipher, bearer(&headers)).await {
        Ok(Some(value)) => reply(StatusCode::OK, value),
        Ok(None) => no_store(StatusCode::NO_CONTENT.into_response()),
        Err(error) => command_response(Err(error), StatusCode::OK, &id),
    }
}

async fn settle_configuration(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<config::ResultInput>, JsonRejection>,
) -> Response {
    let (Ok(Path(application)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if !(1..=255).contains(&body.worker_instance_id.chars().count())
        || body
            .error_code
            .as_ref()
            .is_some_and(|value| value.chars().count() > 100)
        || body
            .error_summary
            .as_ref()
            .is_some_and(|value| value.chars().count() > 500)
    {
        return invalid();
    }
    if crate::credentials::bearer(bearer(&headers)).is_none() {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_bot_credential",
            "Bot worker authentication failed",
            &id,
        );
    }
    command_response(
        config::settle(
            &state.pool,
            bearer(&headers),
            application,
            body,
            correlation(&id),
        )
        .await,
        StatusCode::OK,
        &id,
    )
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid Bot service request"}),
    )
}

fn require_write(state: &Context, uri: &Uri, headers: &HeaderMap) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

fn expected(headers: &HeaderMap, id: &RequestId) -> Result<i128, Response> {
    let raw = headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .filter(|value| (1..=32).contains(&value.len()))
        .ok_or_else(invalid)?;
    let raw = raw.trim();
    let raw = raw.strip_prefix("W/").map(str::trim).unwrap_or(raw);
    raw.trim_matches('"')
        .trim()
        .parse::<i128>()
        .ok()
        .filter(|version| *version > 0)
        .ok_or_else(|| {
            error_response(
                StatusCode::BAD_REQUEST,
                "invalid_if_match",
                "If-Match must be a positive version",
                id,
            )
        })
}

fn revision(response: &mut Response, version: i64) {
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{version}\"")).expect("Bot row version header"),
    );
}

async fn create(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<bots::Create>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &uri, &headers) {
        return error;
    }
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !(1..=100).contains(&body.name.chars().count()) {
        return invalid();
    }
    let key = idempotency_key(&headers);
    let Some(key) = key else {
        return invalid();
    };
    let service = enqueue::resource_id("bot-service", key);
    command_response(
        bots::create(&state.pool, service, body, correlation(&id)).await,
        StatusCode::CREATED,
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
    page: Result<Query<Page>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(page)) = page else {
        return invalid();
    };
    let limit = page.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return invalid();
    }
    command_response(
        bots::list(&state.pool, page.after_id, limit).await,
        StatusCode::OK,
        &id,
    )
}

async fn service(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(service)) = path else {
        return invalid();
    };
    command_response(bots::get(&state.pool, service).await, StatusCode::OK, &id)
}

async fn configuration(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path((service, version))) = path else {
        return invalid();
    };
    command_response(
        history::configuration(&state.pool, service, version).await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Deserialize)]
struct HistoryPage {
    cursor: Option<String>,
    limit: Option<u8>,
}

async fn applications(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    page: Result<Query<HistoryPage>, QueryRejection>,
) -> Response {
    history_page(state, id, headers, path, page, History::Applications).await
}

async fn health(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    page: Result<Query<HistoryPage>, QueryRejection>,
) -> Response {
    history_page(state, id, headers, path, page, History::Health).await
}

async fn history_page(
    state: Context,
    id: RequestId,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    page: Result<Query<HistoryPage>, QueryRejection>,
    kind: History,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(service)), Ok(Query(page))) = (path, page) else {
        return invalid();
    };
    let limit = page.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return invalid();
    }
    let Ok(cursor) = page_cursor::timestamp(page.cursor.as_deref()) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_page_cursor",
            "Page cursor is invalid",
            &id,
        );
    };
    command_response(
        history::list(&state.pool, service, kind, cursor, limit).await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Deserialize)]
struct Grant {
    #[serde(default = "default_ttl")]
    ttl_seconds: u32,
}
fn default_ttl() -> u32 {
    600
}

async fn grant(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Grant>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &uri, &headers) {
        return error;
    }
    let (Ok(Path(service)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if !(60..=86_400).contains(&body.ttl_seconds) {
        return invalid();
    }
    command_response(
        workers::grant(&state.pool, service, body.ttl_seconds, correlation(&id)).await,
        StatusCode::CREATED,
        &id,
    )
}

#[derive(Deserialize)]
struct Registration {
    registration_code: String,
}

async fn register(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    body: Result<Json<Registration>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !(1..=1024).contains(&body.registration_code.chars().count()) {
        return invalid();
    }
    command_response(
        workers::register(&state.pool, &body.registration_code, correlation(&id)).await,
        StatusCode::CREATED,
        &id,
    )
}

async fn rotate(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &uri, &headers) {
        return error;
    }
    let Ok(Path(service)) = path else {
        return invalid();
    };
    let expected = match expected(&headers, &id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    match workers::rotate(&state.pool, service, expected, correlation(&id)).await {
        Ok((value, version)) => {
            let mut response = reply(StatusCode::OK, value);
            revision(&mut response, i64::from(version));
            response
        }
        Err(error) => command_response(Err(error), StatusCode::OK, &id),
    }
}

async fn disable(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &uri, &headers) {
        return error;
    }
    let Ok(Path(service)) = path else {
        return invalid();
    };
    let expected = match expected(&headers, &id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let result = bots::disable(&state.pool, service, expected, correlation(&id)).await;
    let version = result
        .as_ref()
        .ok()
        .and_then(|value: &Value| value["row_version"].as_i64());
    let mut response = command_response(result, StatusCode::OK, &id);
    if let Some(version) = version {
        revision(&mut response, version);
    }
    response
}

async fn heartbeat(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    body: Result<Json<workers::Heartbeat>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return invalid();
    };
    let auth = bearer(&headers);
    command_response(
        workers::heartbeat(&state.pool, auth, body).await,
        StatusCode::OK,
        &id,
    )
}
