use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use sqlx::PgPool;

use super::{RequestId, database_error, error_response, no_store, require_terminal};
use crate::mqtt::{
    Broker,
    session::{self, IssueError, SessionConfig},
};
use crate::terminal_blobs::TerminalBlobs;

#[derive(Clone)]
struct MqttState {
    auth: TerminalBlobs,
    pool: PgPool,
    broker: Broker,
    config: SessionConfig,
}

pub(crate) fn mqtt_routes(pool: PgPool, broker: Broker, config: SessionConfig) -> Router {
    Router::new()
        .route("/api/v1/terminal/mqtt-sessions", post(issue))
        .with_state(MqttState {
            auth: TerminalBlobs::new(pool.clone()),
            pool,
            broker,
            config,
        })
}

async fn issue(
    State(state): State<MqttState>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    match session::issue(&state.pool, &state.broker, &state.config, terminal).await {
        Ok(grant) => no_store(Json(grant).into_response()),
        Err(IssueError::Database(error)) => database_error(error, &id),
        Err(IssueError::DigestMismatch) => error_response(
            StatusCode::CONFLICT,
            "mqtt_session_digest_mismatch",
            "MQTT session digest is invalid",
            &id,
        ),
        Err(IssueError::ProvisioningFailed) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "mqtt_session_provisioning_failed",
            "MQTT session could not be provisioned",
            &id,
        ),
        Err(IssueError::Changed) => error_response(
            StatusCode::CONFLICT,
            "mqtt_session_changed",
            "MQTT session changed concurrently",
            &id,
        ),
    }
}
