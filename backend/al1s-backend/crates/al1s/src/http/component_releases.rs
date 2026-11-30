use std::sync::{Arc, LazyLock};

use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use regex::Regex;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::notifications::command_response;
use super::{
    AdminSessions, RequestId, admin, error_response, internal_error, no_store, reply, require_admin,
};
use crate::component_releases::{ARCHIVE_TYPE, Component, MAX_RANGE, ReleaseInput, Releases};
use crate::inventory::InventoryHost;
use crate::notification::ApiError;

#[derive(Clone)]
struct ReleaseHttpState {
    admin: Arc<AdminSessions>,
    releases: Releases,
    host: Option<InventoryHost>,
}

pub(crate) fn component_release_routes(
    admin: Arc<AdminSessions>,
    releases: Releases,
    host: Option<InventoryHost>,
) -> Router {
    Router::new()
        .route("/api/v1/components/releases", get(list).post(create))
        .route(
            "/api/v1/components/releases/{identity}/upload",
            post(upload),
        )
        .route(
            "/api/v1/components/releases/{identity}/publish",
            post(publish),
        )
        .route(
            "/api/v1/components/internal/releases/{identity}",
            get(manifest),
        )
        .route(
            "/api/v1/components/internal/releases/{identity}/content",
            get(content),
        )
        .with_state(ReleaseHttpState {
            admin,
            releases,
            host,
        })
}

fn invalid() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":"Invalid component release request"}),
    )
}

fn require_write(state: &ReleaseHttpState, headers: &HeaderMap, uri: &Uri) -> Result<(), Response> {
    if !state.admin.csrf(headers, uri) {
        return Err(admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

fn require_host(
    state: &ReleaseHttpState,
    headers: &HeaderMap,
    request: &RequestId,
) -> Result<(), Response> {
    let credential = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if state
        .host
        .as_ref()
        .zip(credential)
        .is_some_and(|(host, credential)| host.authenticates(credential))
    {
        return Ok(());
    }
    Err(error_response(
        StatusCode::UNAUTHORIZED,
        "invalid_component_host",
        "Component executor credential is invalid",
        request,
    ))
}

#[derive(Deserialize)]
struct ReleasePageInput {
    component: Component,
    limit: Option<i64>,
    cursor: Option<Uuid>,
}

async fn list(
    State(state): State<ReleaseHttpState>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    input: Result<Query<ReleasePageInput>, QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Query(input)) = input else {
        return invalid();
    };
    let limit = input.limit.unwrap_or(25);
    if !(1..=25).contains(&limit) {
        return invalid();
    }
    command_response(
        state
            .releases
            .list(input.component, limit, input.cursor)
            .await,
        StatusCode::OK,
        &request,
    )
}

async fn create(
    State(state): State<ReleaseHttpState>,
    Extension(request): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Json<ReleaseInput>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let Ok(Json(input)) = body else {
        return invalid();
    };
    if !input.valid() {
        return invalid();
    }
    command_response(
        state.releases.create(input).await,
        StatusCode::CREATED,
        &request,
    )
}

async fn upload(
    State(state): State<ReleaseHttpState>,
    Extension(request): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let Ok(Path(identity)) = path else {
        return invalid();
    };
    let result = state
        .releases
        .upload(identity)
        .await
        .map(|upload| json!(upload));
    command_response(result, StatusCode::OK, &request)
}

#[derive(Deserialize)]
struct PublishInput {
    row_version: i32,
}

async fn publish(
    State(state): State<ReleaseHttpState>,
    Extension(request): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<PublishInput>, JsonRejection>,
) -> Response {
    if let Err(response) = require_write(&state, &headers, &uri) {
        return response;
    }
    let (Ok(Path(identity)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if body.row_version < 1 {
        return invalid();
    }
    command_response(
        state.releases.publish(identity, body.row_version).await,
        StatusCode::ACCEPTED,
        &request,
    )
}

async fn manifest(
    State(state): State<ReleaseHttpState>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_host(&state, &headers, &request) {
        return response;
    }
    let Ok(Path(identity)) = path else {
        return invalid();
    };
    command_response(
        state
            .releases
            .host_release(identity, false)
            .await
            .map(|(release, _)| release.into_wire()),
        StatusCode::OK,
        &request,
    )
}

pub(super) fn parse_range(headers: &HeaderMap) -> Option<(i64, i64)> {
    static RANGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\Abytes=(0|[1-9][0-9]*)-(0|[1-9][0-9]*)\z").unwrap());
    let captures = RANGE.captures(headers.get(header::RANGE)?.to_str().ok()?)?;
    Some((captures[1].parse().ok()?, captures[2].parse().ok()?))
}

async fn content(
    State(state): State<ReleaseHttpState>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(response) = require_host(&state, &headers, &request) {
        return response;
    }
    let Ok(Path(identity)) = path else {
        return invalid();
    };
    let Some((start, end)) = parse_range(&headers) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_component_range",
            "Use a bounded byte range",
            &request,
        );
    };
    let (release, key) = match state.releases.host_release(identity, true).await {
        Ok((release, Some(key))) => (release, key),
        Ok((_, None)) => return internal_error(&request),
        Err(error) => return command_response(Err(error), StatusCode::OK, &request),
    };
    let (size, sha) = match release.archive_identity() {
        Ok(identity) => identity,
        Err(error) => return command_response(Err(error), StatusCode::OK, &request),
    };
    if start > end || end >= size || end - start >= MAX_RANGE {
        return command_response(
            Err(ApiError::Invalid(
                "invalid_component_range",
                "Request at most 4 MiB within file",
            )),
            StatusCode::OK,
            &request,
        );
    }
    let Ok(bytes) = state.releases.storage.get_range(&key, start, end).await else {
        return internal_error(&request);
    };
    no_store(
        (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_TYPE, ARCHIVE_TYPE.to_owned()),
                (header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}")),
                (header::ETAG, format!("\"sha256:{sha}\"")),
            ],
            bytes,
        )
            .into_response(),
    )
}
