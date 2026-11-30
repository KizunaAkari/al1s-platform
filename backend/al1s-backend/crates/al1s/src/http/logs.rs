use std::time::Duration;

use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::get};
use serde_json::{Value, json};

use super::{LogHttpState, no_store, reply, require_admin};
use crate::retained_logs::{Bot, Filter, LogScope, Source, read_page};

#[derive(Default)]
struct Parameters {
    source: Option<String>,
    level: Option<String>,
}

impl Parameters {
    fn parse(raw: Option<String>) -> Self {
        let mut params = Self::default();
        if let Some(raw) = raw {
            for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
                match key.as_ref() {
                    "source" => params.source = Some(value.into_owned()),
                    "level" => params.level = Some(value.into_owned()),
                    _ => continue,
                }
            }
        }
        params
    }
}

fn invalid(location: &str, field: &str, value: &str, expected: &str) -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail": [{
            "type": "literal_error", "loc": [location, field],
            "msg": format!("Input should be {expected}"), "input": value,
            "ctx": {"expected": expected}
        }]}),
    )
}

async fn bot_log(
    State(state): State<LogHttpState>,
    Path(alias): Path<String>,
    headers: HeaderMap,
    RawQuery(params): RawQuery,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let bot = match alias.as_str() {
        "qq" => Bot::Qq,
        "discord" => Bot::Discord,
        _ => return invalid("path", "alias", &alias, "'qq' or 'discord'"),
    };
    query(state, LogScope::Bot(bot), Parameters::parse(params)).await
}

async fn platform_log(
    State(state): State<LogHttpState>,
    headers: HeaderMap,
    RawQuery(params): RawQuery,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    query(state, LogScope::Platform, Parameters::parse(params)).await
}

async fn query(state: LogHttpState, scope: LogScope, params: Parameters) -> Response {
    let source_name = params.source.as_deref().unwrap_or("all");
    let source = serde_json::from_value::<Source>(Value::String(source_name.into())).ok();
    let (valid, expected) = match scope {
        LogScope::Bot(_) => (
            matches!(
                source,
                Some(Source::All | Source::Bot | Source::Backend | Source::Gateway | Source::Ops)
            ),
            "'all', 'bot', 'backend', 'gateway' or 'ops'",
        ),
        LogScope::Platform => (
            source.is_some_and(|source| source != Source::Bot),
            "'all', 'backend', 'gateway', 'ops', 'postgres', 'mqtt', 'storage', 'qq' or 'discord'",
        ),
    };
    if !valid {
        return invalid("query", "source", source_name, expected);
    }
    let filter = match params.level.as_deref().unwrap_or("important") {
        "important" => Filter::Important,
        "all" => Filter::All,
        value => return invalid("query", "level", value, "'all' or 'important'"),
    };
    let source = source.expect("validated source");
    let read = tokio::task::spawn_blocking(move || {
        read_page(&state.volume, scope, source, filter, chrono::Utc::now())
    });
    match tokio::time::timeout(Duration::from_secs(20), read).await {
        Ok(Ok(Ok(page))) => no_store(Json(page).into_response()),
        _ => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"code": "bot_logs_unavailable"}),
        ),
    }
}

pub(super) fn router(state: LogHttpState) -> Router {
    Router::new()
        .route("/api/v1/bots/containers/{alias}/logs", get(bot_log))
        .route("/api/v1/system/maintenance/logs", get(platform_log))
        .with_state(state)
}
