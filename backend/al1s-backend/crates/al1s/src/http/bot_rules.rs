use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State, rejection::JsonRejection};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::json;
use sqlx::PgPool;

use super::{RequestId, database_error, error_response, notifications::command_response, reply};
use crate::bot_rules::{self, MAX_ACTIVE_RULES};
use crate::{
    notification::review::{
        ingress::{self, RuleMatch},
        lexicon::Service as Lexicon,
    },
    secret_cipher::SecretCipher,
};

#[derive(Clone)]
struct Context {
    pool: PgPool,
    cipher: Arc<SecretCipher>,
    lexicon: Arc<Lexicon>,
}

pub(crate) fn bot_rule_routes(
    pool: PgPool,
    cipher: Arc<SecretCipher>,
    lexicon: Arc<Lexicon>,
) -> Router {
    Router::new()
        .route("/api/v1/bots/worker/forward-rules", get(worker_rules))
        .route(
            "/api/v1/bots/worker/rule-matches",
            post(worker_match).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .with_state(Context {
            pool,
            cipher,
            lexicon,
        })
}

async fn worker_service(
    pool: &PgPool,
    headers: &HeaderMap,
    id: &RequestId,
) -> Result<uuid::Uuid, Response> {
    let credential = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    match bot_rules::authenticate_discord(pool, credential).await {
        Ok(Some(service)) => Ok(service),
        Ok(None) => Err(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_bot_credential",
            "Bot worker authentication failed",
            id,
        )),
        Err(error) => Err(database_error(error, id)),
    }
}

async fn worker_rules(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let service = match worker_service(&state.pool, &headers, &id).await {
        Ok(service) => service,
        Err(error) => return error,
    };
    match bot_rules::enabled(&state.pool, service).await {
        Ok(items) if items.len() <= MAX_ACTIVE_RULES => {
            axum::Json(serde_json::json!({"items": items})).into_response()
        }
        Ok(_) => error_response(
            StatusCode::CONFLICT,
            "discord_rule_limit",
            "Too many enabled rules",
            &id,
        ),
        Err(error) => database_error(error, &id),
    }
}

async fn worker_match(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    body: Result<Json<RuleMatch>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Discord rule match"}),
        );
    };
    if !body.valid_shape() {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":"Invalid Discord rule match"}),
        );
    }
    let service = match worker_service(&state.pool, &headers, &id).await {
        Ok(service) => service,
        Err(error) => return error,
    };
    command_response(
        ingress::receive(&state.pool, &state.cipher, &state.lexicon, service, body).await,
        StatusCode::ACCEPTED,
        &id,
    )
}
