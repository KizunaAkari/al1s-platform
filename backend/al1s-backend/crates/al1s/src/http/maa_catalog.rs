use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::quick_tests::response;
use super::terminals::correlation;
use super::{AdminSessions, RequestId, admin, internal_error, no_store, reply, require_admin};
use crate::maa_catalog::{DocumentInput, Mutation, Placement, Scope, Store, timestamp};
use crate::quick_tests::Error;

mod applications;
mod strategies;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_catalog_http.rs"]
mod tests;

#[derive(Clone)]
struct Context {
    store: Store,
    admin: Arc<AdminSessions>,
}

pub(crate) fn maa_catalog_routes(pool: PgPool, admin: Arc<AdminSessions>) -> Router {
    Router::new()
        .merge(applications::routes())
        .merge(strategies::routes())
        .route("/api/v1/maa/editor/drafts", get(drafts))
        .route("/api/v1/maa/scripts", get(scripts))
        .route(
            "/api/v1/maa/applications/{application_id}/library-scripts",
            get(library),
        )
        .route(
            "/api/v1/maa/scripts/{script_id}",
            get(script).patch(rename).delete(delete),
        )
        .route(
            "/api/v1/maa/scripts/{script_id}/document",
            put(save_document),
        )
        .route(
            "/api/v1/maa/applications/{application_id}/library-scripts/order",
            put(reorder),
        )
        .route(
            "/api/v1/maa/scripts/{script_id}/metadata-actions",
            get(metadata),
        )
        .route("/api/v1/maa/scripts/{script_id}/referrers", get(referrers))
        .route("/api/v1/maa/scripts/{script_id}/versions", get(versions))
        .route(
            "/api/v1/maa/scripts/{script_id}/versions/{script_version_id}",
            get(version),
        )
        .with_state(Context {
            store: Store::new(pool),
            admin,
        })
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid Maa catalog request"}),
    )
}
fn tag(response: &mut Response, version: i64) {
    response.headers_mut().insert(
        header::ETAG,
        HeaderValue::from_str(&format!("\"{version}\"")).expect("numeric ETag"),
    );
}
fn limit(value: Option<u8>, max: u8) -> Option<u8> {
    let value = value.unwrap_or(50);
    (1..=max).contains(&value).then_some(value)
}

pub(super) fn write_key<'a>(
    admin: &AdminSessions,
    headers: &'a HeaderMap,
    uri: &Uri,
) -> Result<&'a str, Response> {
    if !admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(admin, headers)?;
    headers
        .get("idempotency-key")
        .and_then(|key| key.to_str().ok())
        .ok_or_else(invalid)
}

fn if_match(value: &str) -> Result<i64, Error> {
    let mut token = value.trim();
    if token.starts_with("W/") {
        return Err(Error::maa(
            422,
            "invalid_if_match",
            "Weak ETags are not accepted for Maa mutations",
        ));
    }
    if let Some(inner) = token
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    {
        token = inner;
    }
    token
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| token.parse::<i64>().ok())
        .flatten()
        .filter(|value| *value > 0)
        .ok_or(Error::maa(
            422,
            "invalid_if_match",
            "If-Match must contain a positive row version",
        ))
}

fn expected(headers: &HeaderMap, id: &RequestId) -> Result<i64, Response> {
    let value = headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(invalid)?;
    if_match(value).map_err(|error| response(id, StatusCode::OK, Err(error)))
}

#[derive(Copy, Clone)]
pub(super) enum Output {
    Script,
    Application,
    Document,
    StrategySaved,
    StrategyCreated,
    ApplicationDevice,
    Plain,
}

pub(super) fn mutation_reply(
    id: &RequestId,
    result: Result<Mutation, Error>,
    output: Output,
) -> Response {
    let Mutation {
        status,
        mut body,
        replayed,
        created_at,
    } = match result {
        Ok(receipt) => receipt,
        Err(error) => return response(id, StatusCode::OK, Err(error)),
    };
    let Ok(actual) = StatusCode::from_u16(status as u16) else {
        return internal_error(id);
    };
    if !actual.is_success() {
        return internal_error(id);
    }
    let unwrap = match output {
        Output::Document => Some("script"),
        Output::StrategySaved => Some("strategy"),
        _ => None,
    };
    if let Some(field) = unwrap {
        let Some(inner) = body.get_mut(field) else {
            return internal_error(id);
        };
        body = inner.take();
    }
    if matches!(output, Output::ApplicationDevice) {
        body["created_at"] = json!(timestamp(created_at, true));
    }
    if matches!(output, Output::Application) {
        body["icon_data_url"] = serde_json::Value::Null;
    }
    if matches!(output, Output::StrategyCreated)
        && !format_receipt_time(&mut body["published_version"], "created_at")
    {
        return internal_error(id);
    }
    let etag = if matches!(
        output,
        Output::Script
            | Output::Document
            | Output::Application
            | Output::StrategySaved
            | Output::StrategyCreated
    ) {
        let row = if matches!(output, Output::StrategyCreated) {
            &mut body["strategy"]
        } else {
            &mut body
        };
        let Some(version) = row["row_version"].as_i64().filter(|version| *version > 0) else {
            return internal_error(id);
        };
        for field in ["created_at", "updated_at"] {
            if !format_receipt_time(row, field) {
                return internal_error(id);
            }
        }
        Some(version)
    } else {
        None
    };
    let mut reply = if actual == StatusCode::NO_CONTENT {
        no_store(actual.into_response())
    } else {
        super::reply(actual, body)
    };
    reply.headers_mut().insert(
        "idempotency-replayed",
        HeaderValue::from_static(if replayed { "true" } else { "false" }),
    );
    if let Some(version) = etag {
        tag(&mut reply, version);
    }
    reply
}

fn format_receipt_time(row: &mut serde_json::Value, field: &str) -> bool {
    let Some(time) = row[field]
        .as_str()
        .and_then(|time| time.parse::<DateTime<Utc>>().ok())
    else {
        return false;
    };
    row[field] = json!(timestamp(time, true));
    true
}

#[derive(Deserialize)]
struct Rename {
    name: String,
}

async fn rename(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Rename>, JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let (Ok(Path(script)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if !(1..=255).contains(&body.name.chars().count()) {
        return invalid();
    }
    let version = match expected(&headers, &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    mutation_reply(
        &id,
        state
            .store
            .rename(script, version, &body.name, key, correlation(&id))
            .await,
        Output::Script,
    )
}

async fn delete(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let Ok(Path(script)) = path else {
        return invalid();
    };
    let version = match expected(&headers, &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    mutation_reply(
        &id,
        state
            .store
            .delete_script(script, version, key, correlation(&id))
            .await,
        Output::Plain,
    )
}

async fn save_document(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DocumentInput>, JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let (Ok(Path(script)), Ok(Json(input))) = (path, body) else {
        return invalid();
    };
    let version = match expected(&headers, &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    mutation_reply(
        &id,
        state
            .store
            .save_document(script, version, input, key, correlation(&id))
            .await,
        Output::Document,
    )
}

#[derive(Deserialize)]
struct Reorder {
    script_id: Uuid,
    target_id: Uuid,
    placement: Placement,
}

async fn reorder(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Reorder>, JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let (Ok(Path(app)), Ok(Json(input))) = (path, body) else {
        return invalid();
    };
    mutation_reply(
        &id,
        state
            .store
            .reorder(
                app,
                input.script_id,
                input.target_id,
                input.placement,
                key,
                correlation(&id),
            )
            .await,
        Output::Plain,
    )
}

#[derive(Deserialize)]
struct ApplicationPage {
    application_id: Option<Uuid>,
    after_id: Option<Uuid>,
    limit: Option<u8>,
}
#[derive(Deserialize)]
struct DraftPage {
    device_id: Uuid,
    after_id: Option<Uuid>,
    limit: Option<u8>,
}
#[derive(Deserialize)]
struct Page {
    after_id: Option<Uuid>,
    limit: Option<u8>,
}
#[derive(Deserialize)]
struct VersionPage {
    after_revision: Option<i64>,
    limit: Option<u8>,
    newest_first: Option<String>,
}

async fn scripts(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<ApplicationPage>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(query)) = query else {
        return invalid();
    };
    let Some(limit) = limit(query.limit, 200) else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state
            .store
            .scripts(Scope::Active(query.application_id), query.after_id, limit)
            .await,
    )
}

async fn drafts(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<DraftPage>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(query)) = query else {
        return invalid();
    };
    let Some(limit) = limit(query.limit, 200) else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state
            .store
            .scripts(Scope::Drafts(query.device_id), query.after_id, limit)
            .await,
    )
}

async fn library(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<Page>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(app)), Ok(Query(page))) = (path, query) else {
        return invalid();
    };
    let Some(limit) = limit(page.limit, 200) else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state
            .store
            .scripts(Scope::Library(app), page.after_id, limit)
            .await,
    )
}

async fn script(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(script)) = path else {
        return invalid();
    };
    match state.store.script(script).await {
        Ok(script) => {
            let mut result = reply(StatusCode::OK, script.view());
            tag(&mut result, i64::from(script.row_version));
            result
        }
        Err(error) => response(&id, StatusCode::OK, Err(error)),
    }
}

async fn metadata(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(script)) = path else {
        return invalid();
    };
    let result = state
        .store
        .script(script)
        .await
        .map(|script| json!({"rename":null,"row_version":script.row_version}));
    response(&id, StatusCode::OK, result)
}

async fn referrers(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<Page>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(script)), Ok(Query(page))) = (path, query) else {
        return invalid();
    };
    let Some(limit) = limit(page.limit, 100) else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.referrers(script, page.after_id, limit).await,
    )
}

async fn versions(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<VersionPage>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(script)), Ok(Query(page))) = (path, query) else {
        return invalid();
    };
    let Some(limit) = limit(page.limit, 200) else {
        return invalid();
    };
    if page.after_revision.is_some_and(|value| value < 1) {
        return invalid();
    }
    let newest = match page
        .newest_first
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("1" | "on" | "t" | "true" | "y" | "yes") => true,
        None | Some("0" | "off" | "f" | "false" | "n" | "no") => false,
        Some(_) => return invalid(),
    };
    response(
        &id,
        StatusCode::OK,
        state
            .store
            .versions(script, page.after_revision, limit, newest)
            .await,
    )
}

async fn version(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path((script, version))) = path else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.version(script, version).await,
    )
}
