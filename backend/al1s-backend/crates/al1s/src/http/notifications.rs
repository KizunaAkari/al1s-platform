use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, patch, post, put},
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    AdminSessions, RequestId, admin, database_error, error_response, internal_error, no_store,
    reply, require_admin, terminals::correlation,
};
use crate::{
    bot_rules::management as forward_rules,
    notification::{
        ApiError,
        channels::{self as channel_commands, CreateChannel, UpdateChannel},
        enqueue::{self, Source},
        management::{self, CreateRoute, UpdateRoute},
        queries::{self, DeliveryStatus, Kind, Page},
        review::{lexicon::Service as Lexicon, management as review_commands, queries as reviews},
    },
    page_cursor,
    secret_cipher::SecretCipher,
};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/notifications_http.rs"]
mod tests;

#[derive(Clone)]
struct Context {
    pool: PgPool,
    admin: Arc<AdminSessions>,
    cipher: Arc<SecretCipher>,
    lexicon: Arc<Lexicon>,
}

pub(crate) fn notification_routes(
    pool: PgPool,
    admin: Arc<AdminSessions>,
    cipher: Arc<SecretCipher>,
    lexicon: Arc<Lexicon>,
) -> Router {
    Router::new()
        .route(
            "/api/v1/notifications/channels",
            get(channels).post(create_channel),
        )
        .route(
            "/api/v1/notifications/channels/{channel_id}",
            patch(update_channel).delete(delete_channel),
        )
        .route("/api/v1/notifications/intents", post(submit_intent))
        .route("/api/v1/notifications/tests", post(enqueue_test))
        .route(
            "/api/v1/notifications/routes",
            get(routes).post(create_route),
        )
        .route(
            "/api/v1/notifications/routes/{route_id}",
            patch(update_route),
        )
        .route("/api/v1/notifications/deliveries", get(deliveries))
        .route(
            "/api/v1/notifications/discord-forward-rules",
            get(forward_rule_page).post(create_forward_rule),
        )
        .route(
            "/api/v1/notifications/discord-forward-rules/{rule_id}",
            put(update_forward_rule).delete(delete_forward_rule),
        )
        .route("/api/v1/notifications/lexicon", get(lexicon_current))
        .route("/api/v1/notifications/lexicon/update", post(lexicon_update))
        .route(
            "/api/v1/notifications/reviews/{review_id}/approve",
            post(approve_review),
        )
        .route("/api/v1/notifications/reviews/batch", post(review_batch))
        .route("/api/v1/notifications/reviews", get(review_page))
        .route(
            "/api/v1/notifications/reviews/{review_id}",
            get(review_detail),
        )
        .route(
            "/api/v1/notifications/deliveries/{delivery_id}",
            get(delivery),
        )
        .route(
            "/api/v1/notifications/sources/{source_event_id}",
            get(source),
        )
        .with_state(Context {
            pool,
            admin,
            cipher,
            lexicon,
        })
}

#[derive(Deserialize)]
struct ForwardRulePage {
    bot_service_id: Uuid,
    after_id: Option<Uuid>,
    limit: Option<u8>,
}

async fn forward_rule_page(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<ForwardRulePage>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(query)) = query else {
        return validation("Invalid Discord rule page");
    };
    let limit = query.limit.unwrap_or(50);
    if !(1..=50).contains(&limit) {
        return validation("Invalid Discord rule page");
    }
    command_response(
        forward_rules::list(&state.pool, query.bot_service_id, query.after_id, limit).await,
        StatusCode::OK,
        &id,
    )
}

fn rule_version(headers: &HeaderMap) -> Result<i128, Response> {
    headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i128>().ok())
        .filter(|value| *value >= 1)
        .ok_or_else(|| validation("Invalid Discord rule version"))
}

async fn create_forward_rule(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<forward_rules::Rule>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Json(body)) = body else {
        return validation("Invalid Discord rule");
    };
    if !body.shape_valid() {
        return validation("Invalid Discord rule");
    }
    command_response(
        forward_rules::save(&state.pool, body, None).await,
        StatusCode::CREATED,
        &id,
    )
}

async fn update_forward_rule(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<forward_rules::Rule>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let (Ok(Path(rule)), Ok(Json(body))) = (path, body) else {
        return validation("Invalid Discord rule");
    };
    if !body.shape_valid() {
        return validation("Invalid Discord rule");
    }
    let version = match rule_version(&headers) {
        Ok(version) => version,
        Err(error) => return error,
    };
    command_response(
        forward_rules::save(&state.pool, body, Some((rule, version))).await,
        StatusCode::OK,
        &id,
    )
}

async fn delete_forward_rule(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Path(rule)) = path else {
        return validation("Invalid Discord rule ID");
    };
    let version = match rule_version(&headers) {
        Ok(version) => version,
        Err(error) => return error,
    };
    match forward_rules::delete(&state.pool, rule, version).await {
        Ok(()) => no_store(StatusCode::NO_CONTENT.into_response()),
        Err(error) => command_response(Err(error), StatusCode::NO_CONTENT, &id),
    }
}

async fn lexicon_current(State(state): State<Context>, headers: HeaderMap) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    match state.lexicon.current(&state.pool).await {
        Ok(current) => reply(StatusCode::OK, current),
        Err(()) => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"code":"lexicon_unavailable"}),
        ),
    }
}

async fn lexicon_update(State(state): State<Context>, uri: Uri, headers: HeaderMap) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    match state.lexicon.update(&state.pool).await {
        Ok(changed) => reply(StatusCode::OK, json!({"changed":changed})),
        Err(()) => reply(
            StatusCode::BAD_GATEWAY,
            json!({"code":"lexicon_update_failed","message":"更新失败; 保留之前有效的词库。"}),
        ),
    }
}

async fn create_channel(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<CreateChannel>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Json(body)) = body else {
        return validation("Invalid notification channel");
    };
    if !body.valid_shape() {
        return validation("Invalid notification channel");
    }
    let channel = match resource_id(&headers, "notification-channel") {
        Ok(channel) => channel,
        Err(error) => return error,
    };
    command_response(
        channel_commands::create(&state.pool, &state.cipher, channel, body, correlation(&id)).await,
        StatusCode::CREATED,
        &id,
    )
}

async fn update_channel(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<UpdateChannel>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let (Ok(Path(channel)), Ok(Json(body))) = (path, body) else {
        return validation("Invalid notification channel");
    };
    if !body.valid_shape() {
        return validation("Invalid notification channel");
    }
    let expected = match expected_version(&headers, &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    updated_response(
        channel_commands::update(
            &state.pool,
            &state.cipher,
            channel,
            expected,
            body,
            correlation(&id),
        )
        .await,
        &id,
    )
}

async fn delete_channel(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Path(channel)) = path else {
        return validation("Invalid notification channel ID");
    };
    let expected = match expected_version(&headers, &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    match channel_commands::delete(&state.pool, channel, expected, correlation(&id)).await {
        Ok(()) => no_store(StatusCode::NO_CONTENT.into_response()),
        Err(error) => command_response(Err(error), StatusCode::NO_CONTENT, &id),
    }
}

fn require_write(state: &Context, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

pub(super) fn command_response(
    result: Result<Value, ApiError>,
    status: StatusCode,
    id: &RequestId,
) -> Response {
    match result {
        Ok(value) => reply(status, value),
        Err(ApiError::External(status, code, message)) => error_response(
            StatusCode::from_u16(status).expect("external status"),
            code,
            message,
            id,
        ),
        Err(ApiError::Unauthorized(code, message)) => {
            error_response(StatusCode::UNAUTHORIZED, code, message, id)
        }
        Err(ApiError::Invalid(code, message)) => {
            error_response(StatusCode::BAD_REQUEST, code, message, id)
        }
        Err(ApiError::InvalidDetail(code, message)) => {
            error_response(StatusCode::BAD_REQUEST, code, &message, id)
        }
        Err(ApiError::Conflict(code, message)) => {
            error_response(StatusCode::CONFLICT, code, message, id)
        }
        Err(ApiError::ConflictDetail(code, message)) => {
            error_response(StatusCode::CONFLICT, code, &message, id)
        }
        Err(ApiError::Forbidden(code, message)) => {
            error_response(StatusCode::FORBIDDEN, code, message, id)
        }
        Err(ApiError::Missing(code, message)) => {
            error_response(StatusCode::NOT_FOUND, code, message, id)
        }
        Err(ApiError::Gone(code, message)) => error_response(StatusCode::GONE, code, message, id),
        Err(ApiError::Database(error)) => database_error(error, id),
        Err(ApiError::Incomplete) => internal_error(id),
    }
}

#[derive(Deserialize)]
struct ReviewFilter {
    state: Option<reviews::State>,
}

async fn review_page(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<PageQuery>, QueryRejection>,
    filter: Result<Query<ReviewFilter>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(filter)) = filter else {
        return validation("Invalid review state");
    };
    if query.as_ref().is_ok_and(|Query(query)| {
        query.limit.is_some_and(|limit| limit > 50)
            || query
                .cursor
                .as_ref()
                .is_some_and(|cursor| cursor.chars().count() > 512)
    }) {
        return validation("Invalid review page query");
    }
    let bounds = match PageQuery::bounds(query, &id) {
        Ok(bounds) => bounds,
        Err(error) => return error,
    };
    command_response(
        reviews::list(&state.pool, filter.state, bounds).await,
        StatusCode::OK,
        &id,
    )
}

async fn review_detail(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(review)) = path else {
        return validation("Invalid review ID");
    };
    command_response(
        reviews::detail(&state.pool, &state.cipher, review).await,
        StatusCode::OK,
        &id,
    )
}

fn expected_version(headers: &HeaderMap, id: &RequestId) -> Result<i128, Response> {
    let raw = headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .filter(|value| (1..=32).contains(&value.len()))
        .ok_or_else(|| validation("Invalid notification If-Match header"))?;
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
                "If-Match must contain a positive row version",
                id,
            )
        })
}

async fn approve_review(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<review_commands::Approve>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let (Ok(Path(review)), Ok(Json(body))) = (path, body) else {
        return validation("Invalid review approval");
    };
    if body.row_version < 1
        || body
            .text
            .as_ref()
            .is_some_and(|value| !(1..=16_000).contains(&value.chars().count()))
    {
        return validation("Invalid review approval");
    }
    command_response(
        review_commands::approve(&state.pool, &state.cipher, review, body).await,
        StatusCode::OK,
        &id,
    )
}

async fn review_batch(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<review_commands::Batch>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Json(body)) = body else {
        return validation("Invalid review batch");
    };
    if !(1..=50).contains(&body.ids.len()) {
        return validation("Invalid review batch");
    }
    command_response(
        review_commands::batch(&state.pool, &state.cipher, body).await,
        StatusCode::OK,
        &id,
    )
}

async fn create_route(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<CreateRoute>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Json(body)) = body else {
        return validation("Invalid notification route");
    };
    if !body.valid_shape() {
        return validation("Invalid notification route");
    }
    let route = match resource_id(&headers, "notification-route") {
        Ok(route) => route,
        Err(error) => return error,
    };
    command_response(
        management::create_route(&state.pool, route, body, correlation(&id)).await,
        StatusCode::CREATED,
        &id,
    )
}

async fn update_route(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<UpdateRoute>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let (Ok(Path(route)), Ok(Json(body))) = (path, body) else {
        return validation("Invalid notification route");
    };
    if !body.valid_shape() {
        return validation("Invalid notification route");
    }
    let expected = match expected_version(&headers, &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    updated_response(
        management::update_route(&state.pool, route, expected, body, correlation(&id)).await,
        &id,
    )
}

fn updated_response(updated: Result<Value, ApiError>, id: &RequestId) -> Response {
    let version = updated
        .as_ref()
        .ok()
        .and_then(|value| value["row_version"].as_i64());
    let mut response = command_response(updated, StatusCode::OK, id);
    if let Some(version) = version {
        response.headers_mut().insert(
            header::ETAG,
            HeaderValue::from_str(&format!("\"{version}\"")).expect("version header"),
        );
    }
    response
}

fn resource_id(headers: &HeaderMap, operation: &str) -> Result<Uuid, Response> {
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| (1..=128).contains(&value.len()))
        .ok_or_else(|| validation("Invalid notification Idempotency-Key"))?;
    Ok(enqueue::resource_id(operation, key))
}

#[derive(Deserialize)]
struct IntentInput {
    source_event_id: Uuid,
    source_type: String,
    source_id: Uuid,
    notification_kind: Kind,
    occurred_at: DateTime<Utc>,
    summary: String,
}

async fn submit_intent(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<IntentInput>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Json(body)) = body else {
        return validation("Invalid notification intent");
    };
    if !matches!(
        body.notification_kind,
        Kind::ScriptFailure | Kind::ConditionalSkip | Kind::StorageLow | Kind::TerminalAlert
    ) || !(1..=100).contains(&body.source_type.chars().count())
        || !(1..=2000).contains(&body.summary.chars().count())
    {
        return validation("Invalid notification intent");
    }
    let result = enqueue::materialize(
        &state.pool,
        Source {
            event: body.source_event_id,
            kind: body.notification_kind.name(),
            source_type: &body.source_type,
            id: body.source_id,
            correlation: correlation(&id),
            occurred_at: body.occurred_at,
            payload: json!({"summary":body.summary}),
        },
    )
    .await;
    command_response(result, StatusCode::ACCEPTED, &id)
}

#[derive(Deserialize)]
struct TestInput {
    channel_id: Uuid,
    targets: Vec<String>,
    summary: String,
}

async fn enqueue_test(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<TestInput>, JsonRejection>,
) -> Response {
    if let Err(error) = require_write(&state, &headers, &uri) {
        return error;
    }
    let Ok(Json(body)) = body else {
        return validation("Invalid notification test request");
    };
    if !(1..=50).contains(&body.targets.len())
        || !(1..=2000).contains(&body.summary.chars().count())
    {
        return validation("Invalid notification test request");
    }
    let event = match resource_id(&headers, "notification-test") {
        Ok(event) => event,
        Err(error) => return error,
    };
    let result = enqueue::test(
        &state.pool,
        event,
        body.channel_id,
        body.targets,
        body.summary,
        correlation(&id),
    )
    .await;
    command_response(result, StatusCode::ACCEPTED, &id)
}

#[derive(Deserialize)]
struct PageQuery {
    cursor: Option<String>,
    limit: Option<u8>,
}

impl PageQuery {
    fn bounds(
        query: Result<Query<Self>, QueryRejection>,
        id: &RequestId,
    ) -> Result<Page, Response> {
        let Ok(Query(query)) = query else {
            return Err(validation("Invalid notification page query"));
        };
        let limit = query.limit.unwrap_or(50);
        if !(1..=100).contains(&limit) {
            return Err(validation("Invalid notification page limit"));
        }
        let before = page_cursor::timestamp(query.cursor.as_deref()).map_err(|_| {
            error_response(
                StatusCode::BAD_REQUEST,
                "invalid_page_cursor",
                "Page cursor is invalid",
                id,
            )
        })?;
        Ok(Page { before, limit })
    }
}

fn validation(detail: &'static str) -> Response {
    reply(StatusCode::UNPROCESSABLE_ENTITY, json!({"detail":detail}))
}

fn page_response(result: Result<Value, sqlx::Error>, id: &RequestId) -> Response {
    match result {
        Ok(data) => reply(StatusCode::OK, data),
        Err(error) => database_error(error, id),
    }
}

fn detail_response(
    result: Result<Option<Value>, sqlx::Error>,
    code: &'static str,
    message: &'static str,
    id: &RequestId,
) -> Response {
    match result {
        Ok(Some(data)) => reply(StatusCode::OK, data),
        Ok(None) => error_response(StatusCode::NOT_FOUND, code, message, id),
        Err(error) => database_error(error, id),
    }
}

async fn channels(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let bounds = match PageQuery::bounds(query, &id) {
        Ok(bounds) => bounds,
        Err(error) => return error,
    };
    page_response(queries::channels(&state.pool, bounds).await, &id)
}

#[derive(Deserialize)]
struct RouteFilter {
    notification_kind: Option<Kind>,
}

async fn routes(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<PageQuery>, QueryRejection>,
    filter: Result<Query<RouteFilter>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(filter)) = filter else {
        return validation("Invalid notification kind");
    };
    let bounds = match PageQuery::bounds(query, &id) {
        Ok(bounds) => bounds,
        Err(error) => return error,
    };
    page_response(
        queries::routes(&state.pool, filter.notification_kind, bounds).await,
        &id,
    )
}

#[derive(Deserialize)]
struct DeliveryFilter {
    status: Option<DeliveryStatus>,
    notification_kind: Option<Kind>,
}

async fn deliveries(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<PageQuery>, QueryRejection>,
    filter: Result<Query<DeliveryFilter>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(filter)) = filter else {
        return validation("Invalid notification delivery filter");
    };
    let bounds = match PageQuery::bounds(query, &id) {
        Ok(bounds) => bounds,
        Err(error) => return error,
    };
    page_response(
        queries::deliveries(&state.pool, filter.status, filter.notification_kind, bounds).await,
        &id,
    )
}

async fn delivery(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(delivery)) = path else {
        return validation("Invalid notification delivery ID");
    };
    detail_response(
        queries::delivery(&state.pool, delivery).await,
        "notification_delivery_not_found",
        "Delivery not found",
        &id,
    )
}

async fn source(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(event)) = path else {
        return validation("Invalid notification source event ID");
    };
    detail_response(
        queries::source(&state.pool, event).await,
        "notification_intent_not_found",
        "Source event not received",
        &id,
    )
}
