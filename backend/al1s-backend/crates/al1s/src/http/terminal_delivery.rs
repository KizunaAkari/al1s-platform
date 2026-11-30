use std::sync::Arc;

use axum::extract::{Path, RawQuery, State, rejection::JsonRejection};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::Utc;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{RequestId, database_error, error_response, internal_error, reply, require_terminal};
use crate::delivery::{
    self, AcknowledgementInput, Error, PermitSigner, PrestartInput, ReceiptInput, ResultInput,
    StartInput,
};
use crate::lineup::Catalog;
use crate::terminal_blobs::TerminalBlobs;

#[derive(Clone)]
struct DeliveryState {
    auth: TerminalBlobs,
    pool: PgPool,
    signer: PermitSigner,
    catalog: Arc<Catalog>,
}

pub(crate) fn delivery_routes(pool: PgPool, signer: PermitSigner, catalog: Arc<Catalog>) -> Router {
    Router::new()
        .route("/api/v1/terminal/commands", get(list_commands))
        .route(
            "/api/v1/terminal/task-packages/{package_id}",
            get(get_package),
        )
        .route(
            "/api/v1/terminal/commands/{command_id}/acknowledgement",
            post(acknowledge),
        )
        .route(
            "/api/v1/terminal/task-packages/{package_id}/receipt",
            post(receipt),
        )
        .route("/api/v1/terminal/attempts/{attempt_id}/start", post(start))
        .route(
            "/api/v1/terminal/attempts/{attempt_id}/result",
            post(result),
        )
        .route(
            "/api/v1/terminal/attempts/{attempt_id}/prestart-failure",
            post(prestart_failure),
        )
        .with_state(DeliveryState {
            auth: TerminalBlobs::new(pool.clone()),
            pool,
            signer,
            catalog,
        })
}

async fn receipt(
    State(state): State<DeliveryState>,
    Extension(id): Extension<RequestId>,
    Path(package): Path<String>,
    headers: HeaderMap,
    body: Result<Json<ReceiptInput>, JsonRejection>,
) -> Response {
    let Ok(package_id) = package.parse() else {
        return malformed_uuid("package_id", package);
    };
    let Ok(Json(body)) = body else {
        return invalid_body("Invalid package receipt");
    };
    if body.protocol_version == 0 {
        return protocol_minimum();
    }
    for (field, value, maximum) in [
        ("rejection_code", body.rejection_code.as_ref(), 64),
        ("diagnostic", body.diagnostic.as_ref(), 512),
    ] {
        if let Some(value) = value.filter(|value| value.chars().count() > maximum) {
            return reply(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail":[
                    {"type":"string_too_long","loc":["body",field],"msg":format!("String should have at most {maximum} characters"),
                     "input":value,"ctx":{"max_length":maximum}}
                ]}),
            );
        }
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    match delivery::receive(
        &state.pool,
        &state.signer,
        terminal,
        package_id,
        body,
        correlation(&id),
    )
    .await
    {
        Ok(response) => reply(StatusCode::OK, response),
        Err(error) => fault(error, &id),
    }
}

async fn start(
    State(state): State<DeliveryState>,
    Extension(id): Extension<RequestId>,
    Path(attempt): Path<String>,
    headers: HeaderMap,
    body: Result<Json<StartInput>, JsonRejection>,
) -> Response {
    let Ok(attempt_id) = attempt.parse() else {
        return malformed_uuid("attempt_id", attempt);
    };
    let Ok(Json(body)) = body else {
        return invalid_body("Invalid attempt start");
    };
    if body.protocol_version == 0 {
        return protocol_minimum();
    }
    if !(1..=255).contains(&body.offline_permit_token.chars().count()) {
        return invalid_body("Invalid offline start permit length");
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    match delivery::start(
        &state.pool,
        &state.signer,
        terminal,
        attempt_id,
        body,
        correlation(&id),
    )
    .await
    {
        Ok(response) => reply(StatusCode::OK, response),
        Err(error) => fault(error, &id),
    }
}

async fn prestart_failure(
    State(state): State<DeliveryState>,
    Extension(id): Extension<RequestId>,
    Path(attempt): Path<String>,
    headers: HeaderMap,
    body: Result<Json<PrestartInput>, JsonRejection>,
) -> Response {
    let Ok(attempt_id) = attempt.parse() else {
        return malformed_uuid("attempt_id", attempt);
    };
    let Ok(Json(body)) = body else {
        return invalid_body("Invalid prestart report");
    };
    if body.protocol_version == 0 {
        return protocol_minimum();
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    match delivery::settle_prestart(
        &state.pool,
        &state.catalog,
        terminal,
        attempt_id,
        body,
        correlation(&id),
    )
    .await
    {
        Ok(response) => reply(StatusCode::OK, response),
        Err(error) => fault(error, &id),
    }
}

async fn result(
    State(state): State<DeliveryState>,
    Extension(id): Extension<RequestId>,
    Path(attempt): Path<String>,
    headers: HeaderMap,
    body: Result<Json<ResultInput>, JsonRejection>,
) -> Response {
    let Ok(attempt_id) = attempt.parse() else {
        return malformed_uuid("attempt_id", attempt);
    };
    let Ok(Json(body)) = body else {
        return invalid_body("Invalid attempt result");
    };
    if body.protocol_version == 0 {
        return protocol_minimum();
    }
    if body.lease_version < 1 {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":[{
              "type":"greater_than_equal","loc":["body","lease_version"],"input":body.lease_version,
              "msg":"Input should be greater than or equal to 1","ctx":{"ge":1}
            }]}),
        );
    }
    if let Some(error) = body
        .error_code
        .as_ref()
        .filter(|error| error.chars().count() > 100)
    {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":[{
              "type":"string_too_long","loc":["body","error_code"],"input":error,
              "msg":"String should have at most 100 characters","ctx":{"max_length":100}
            }]}),
        );
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    match delivery::receive_result(
        &state.pool,
        &state.catalog,
        terminal,
        attempt_id,
        body,
        correlation(&id),
    )
    .await
    {
        Ok(response) => reply(StatusCode::OK, response),
        Err(error) => fault(error, &id),
    }
}

fn limit(query: Option<&str>) -> Result<u8, Response> {
    let Some(raw) = query.and_then(|text| {
        url::form_urlencoded::parse(text.as_bytes())
            .filter(|(name, _)| name == "limit")
            .map(|(_, value)| value.into_owned())
            .last()
    }) else {
        return Ok(50);
    };
    let (kind, message, bounds) = match raw.trim().parse::<i64>() {
        Ok(value @ 1..=50) => return Ok(value as u8),
        Ok(value) if value < 1 => (
            "greater_than_equal",
            "Input should be greater than or equal to 1",
            Some(json!({"ge":1})),
        ),
        Ok(_) => (
            "less_than_equal",
            "Input should be less than or equal to 50",
            Some(json!({"le":50})),
        ),
        Err(_) => (
            "int_parsing",
            "Input should be a valid integer, unable to parse string as an integer",
            None,
        ),
    };
    let mut detail = json!({"type":kind,"loc":["query","limit"],"msg":message,"input":raw});
    if let Some(ctx) = bounds {
        detail["ctx"] = ctx;
    }
    Err(reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":[detail]}),
    ))
}

async fn list_commands(
    State(state): State<DeliveryState>,
    Extension(id): Extension<RequestId>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let limit = match limit(query.as_deref()) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    match delivery::pending(&state.pool, terminal, limit, Utc::now()).await {
        Ok(commands) => Json(json!({"items":commands})).into_response(),
        Err(error) => database_error(error, &id),
    }
}

async fn get_package(
    State(state): State<DeliveryState>,
    Extension(id): Extension<RequestId>,
    Path(value): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Ok(package) = value.parse() else {
        return malformed_uuid("package_id", value);
    };
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    match delivery::package(&state.pool, terminal, package).await {
        Ok(package) => Json(package).into_response(),
        Err(error) => fault(error, &id),
    }
}

async fn acknowledge(
    State(state): State<DeliveryState>,
    Extension(id): Extension<RequestId>,
    Path(command): Path<String>,
    headers: HeaderMap,
    body: Result<Json<AcknowledgementInput>, JsonRejection>,
) -> Response {
    let Ok(command_id) = command.parse() else {
        return malformed_uuid("command_id", command);
    };
    let Ok(Json(body)) = body else {
        return invalid_body("Invalid cancellation acknowledgement");
    };
    if body.protocol_version == 0 {
        return protocol_minimum();
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    match delivery::acknowledge(&state.pool, terminal, command_id, body, correlation(&id)).await {
        Ok(ack) => Json(ack).into_response(),
        Err(error) => fault(error, &id),
    }
}

fn invalid_body(message: &str) -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":[
            {"type":"value_error","loc":["body"],"msg":message}
        ]}),
    )
}

fn protocol_minimum() -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":[
            {"type":"greater_than_equal","loc":["body","protocol_version"],
             "msg":"Input should be greater than or equal to 1","input":0,"ctx":{"ge":1}}
        ]}),
    )
}

fn correlation(id: &RequestId) -> Uuid {
    id.0.to_str()
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(Uuid::nil())
}

fn malformed_uuid(name: &str, value: String) -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":[{
            "type":"uuid_parsing","loc":["path",name],"msg":"Input should be a valid UUID","input":value
        }]}),
    )
}

fn fault(error: Error, request: &RequestId) -> Response {
    match error {
        Error::Invalid(code, message) => {
            error_response(StatusCode::BAD_REQUEST, code, message, request)
        }
        Error::Missing(code, message) => {
            error_response(StatusCode::NOT_FOUND, code, message, request)
        }
        Error::Conflict(code, message) => {
            error_response(StatusCode::CONFLICT, code, message, request)
        }
        Error::Database(error) => database_error(error, request),
        Error::Unexpected => internal_error(request),
    }
}
