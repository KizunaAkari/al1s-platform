use std::sync::Arc;

use axum::{
    Extension, Router,
    body::to_bytes,
    extract::{Path, Request, State, rejection::PathRejection},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use serde_json::json;
use sqlx::PgPool;

use super::{
    AdminSessions, RequestId, admin, database_error, error_response, no_store, reply, require_admin,
};
use crate::bot_proxy::{BotProxy, RequestPlan, RouteError, admin_plan, worker_plan};
use crate::bot_rules::authenticate_discord;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/bot_proxy.rs"]
mod tests;

#[derive(Clone)]
struct Routes {
    admin: Arc<AdminSessions>,
    pool: PgPool,
    proxy: BotProxy,
}

pub(crate) fn bot_proxy_routes(admin: Arc<AdminSessions>, pool: PgPool, proxy: BotProxy) -> Router {
    Router::new()
        .route("/api/v1/bots/ai/local-vision/status", get(vision))
        .route("/api/v1/bots/ai/{*path}", any(admin_forward))
        .route("/api/v1/bots/quant/{*path}", any(admin_forward))
        .route("/api/v1/bots/freqtrade/{*path}", any(admin_forward))
        .route("/api/v1/bots/trading/{*path}", any(admin_forward))
        .route("/api/v1/bots/memes/{*path}", any(admin_forward))
        .route("/api/v1/bots/worker/memes/{*path}", any(worker_forward))
        .with_state(Routes { admin, pool, proxy })
}

async fn admin_forward(
    State(state): State<Routes>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let method = request.method();
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && !state.admin.csrf(request.headers(), request.uri())
    {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(response) = require_admin(&state.admin, request.headers()) {
        return response;
    }
    let Ok(Path(path)) = path else {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid Bot runtime path");
    };
    let group = request
        .uri()
        .path()
        .strip_prefix("/api/v1/bots/")
        .and_then(|path| path.split_once('/'))
        .map(|(group, _)| group)
        .unwrap_or_default();
    match admin_plan(group, &path, method.as_str(), request.uri().query()) {
        Ok(plan) => forward(&state.proxy, plan, request).await,
        Err(RouteError(status, message)) => detail(status, message),
    }
}

async fn worker_forward(
    State(state): State<Routes>,
    Extension(id): Extension<RequestId>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let Ok(Path(path)) = path else {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid Bot runtime path");
    };
    let mut plan = match worker_plan(&path, request.method().as_str()) {
        Ok(plan) => plan,
        Err(RouteError(status, message)) => return detail(status, message),
    };
    let credential = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match authenticate_discord(&state.pool, credential).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return error_response(
                StatusCode::UNAUTHORIZED,
                "invalid_bot_credential",
                "Bot worker authentication failed",
                &id,
            );
        }
        Err(error) => return database_error(error, &id),
    }
    if let Err(RouteError(status, message)) = plan.worker_query(request.uri().query()) {
        return detail(status, message);
    }
    forward(&state.proxy, plan, request).await
}

async fn vision(State(state): State<Routes>, request: Request) -> Response {
    if let Err(response) = require_admin(&state.admin, request.headers()) {
        return response;
    }
    if request.uri().query().is_some_and(|query| !query.is_empty()) {
        return detail(StatusCode::BAD_REQUEST, "invalid_ai_query");
    }
    reply(
        StatusCode::OK,
        json!({"state":state.proxy.local_vision().await}),
    )
}

async fn forward(proxy: &BotProxy, plan: RequestPlan, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let Ok(body) = to_bytes(body, plan.limit).await else {
        return detail(StatusCode::PAYLOAD_TOO_LARGE, plan.size_error);
    };
    match proxy
        .forward(plan, parts.method, body, &parts.headers)
        .await
    {
        Ok(response) => no_store(
            (
                response.status,
                [
                    (header::CONTENT_TYPE, response.media_type),
                    (
                        header::X_CONTENT_TYPE_OPTIONS,
                        "nosniff".parse().expect("fixed response header"),
                    ),
                ],
                response.body,
            )
                .into_response(),
        ),
        Err(error) => detail(StatusCode::SERVICE_UNAVAILABLE, error.message()),
    }
}

fn detail(status: StatusCode, message: &'static str) -> Response {
    reply(status, json!({"detail":message}))
}
