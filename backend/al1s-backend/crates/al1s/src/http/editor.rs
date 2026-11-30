mod direct;
mod foreground;
mod reverse;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/editor.rs"]
mod editor_tests;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Bytes, to_bytes};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Json, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::{
    AdminSessions, RequestId, admin, database_error, error_response, internal_error, no_store,
    reply, require_admin, require_terminal,
};
use crate::editor::{self, CHANNELS, Connection, MAX_FRAME, Session, Status, UPLINKS};
use crate::terminal_blobs::TerminalBlobs;

const SEND: Duration = Duration::from_secs(3);
const AUTH_CHECK: Duration = Duration::from_secs(5);
const REACH_INTERVAL: Duration = Duration::from_secs(10);
const REACH_AUTH_CHECK: Duration = Duration::from_secs(30);
const OCR_MAX: usize = 4 * 1024 * 1024;

#[derive(Clone)]
struct Context {
    store: editor::Store,
    catalog: crate::maa_catalog::Store,
    config: editor::Config,
    admin: Arc<AdminSessions>,
    auth: TerminalBlobs,
    browser_origins: Arc<[String]>,
    hub: Arc<reverse::Hub>,
    shutdown: watch::Receiver<bool>,
    tasks: TaskTracker,
}

pub(crate) fn editor_routes(
    pool: PgPool,
    config: editor::Config,
    admin: Arc<AdminSessions>,
    origins: Vec<String>,
    shutdown: watch::Receiver<bool>,
    tasks: TaskTracker,
) -> Router {
    let state = Context {
        store: editor::Store::new(pool.clone(), &config),
        catalog: crate::maa_catalog::Store::new(pool.clone()),
        config,
        admin,
        auth: TerminalBlobs::new(pool),
        browser_origins: origins.into(),
        hub: Arc::new(reverse::Hub::default()),
        shutdown,
        tasks,
    };
    Router::new()
        .route("/api/v1/maa/editor/foreground", get(foreground::get))
        .route(
            "/api/v1/maa/editor/scripts",
            post(foreground::create_script),
        )
        .route("/api/v1/editor-sessions", get(current).post(create))
        .route(
            "/api/v1/editor-sessions/{session}",
            get(detail).delete(close),
        )
        .route("/api/v1/editor-sessions/{session}/ocr", post(ocr))
        .route(
            "/api/v1/editor-sessions/{session}/channels/{channel}",
            get(browser_ws),
        )
        .route("/api/v1/terminal/editor-sessions", get(list))
        .route(
            "/api/v1/terminal/editor-sessions/{session}/report",
            post(report),
        )
        .route(
            "/api/v1/terminal/editor-sessions/{session}/uplink/{channel}",
            get(uplink_ws),
        )
        .route("/api/v1/terminal/reachability", get(reachability_ws))
        .with_state(state)
}

fn operator(state: &Context, headers: &HeaderMap, write: Option<&Uri>) -> Result<(), Response> {
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(detail_error(
            StatusCode::FORBIDDEN,
            "Operator context required",
        ));
    }
    if write.is_some_and(|uri| !state.admin.csrf(headers, uri)) {
        return Err(admin::error(StatusCode::FORBIDDEN, "csrf_rejected"));
    }
    require_admin(&state.admin, headers)
}

fn detail_error(status: StatusCode, detail: &str) -> Response {
    reply(status, json!({"detail": detail}))
}

fn editor_error(error: editor::Error, id: &RequestId) -> Response {
    match error {
        editor::Error::Missing(code, message) => {
            error_response(StatusCode::NOT_FOUND, code, message, id)
        }
        editor::Error::Conflict(code, message) => {
            error_response(StatusCode::CONFLICT, code, message, id)
        }
        editor::Error::Invalid(code, message) => {
            error_response(StatusCode::BAD_REQUEST, code, message, id)
        }
        editor::Error::Secret => internal_error(id),
        editor::Error::Database(error) => database_error(error, id),
    }
}

fn result<T: Serialize>(
    result: Result<T, editor::Error>,
    status: StatusCode,
    id: &RequestId,
) -> Response {
    match result {
        Ok(value) => no_store((status, Json(value)).into_response()),
        Err(error) => editor_error(error, id),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Device {
    device_id: Uuid,
}

async fn create(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    uri: Uri,
    headers: HeaderMap,
    input: Result<Json<Device>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, Some(&uri)) {
        return response;
    }
    let (Ok(Json(input)), Some(key)) = (input, uuid_header(&headers, "idempotency-key")) else {
        return detail_error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid editor request");
    };
    result(
        state.store.create(input.device_id, key).await,
        StatusCode::CREATED,
        &id,
    )
}

fn uuid_header(headers: &HeaderMap, name: &'static str) -> Option<Uuid> {
    headers.get(name)?.to_str().ok()?.parse().ok()
}

async fn current(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<Device>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Err(response) = operator(&state, &headers, None) {
        return response;
    }
    let Ok(Query(query)) = query else {
        return detail_error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid device id");
    };
    result(
        state.store.current(query.device_id).await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Serialize)]
struct Detail {
    #[serde(flatten)]
    session: Session,
    connection: Option<Connection>,
}

async fn detail(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = operator(&state, &headers, None) {
        return response;
    }
    let detail = state
        .store
        .detail(session)
        .await
        .map(|(item, connection)| Detail {
            session: item,
            connection: connection
                .map(|connection| state.config.browser_connection(session, connection)),
        });
    result(detail, StatusCode::OK, &id)
}

async fn close(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    Path(session): Path<Uuid>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = operator(&state, &headers, Some(&uri)) {
        return response;
    }
    result(state.store.close(session).await, StatusCode::OK, &id)
}

#[derive(Deserialize)]
struct Limit {
    limit: Option<u8>,
}

async fn list(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<Limit>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Some(limit) = query
        .ok()
        .map(|Query(query)| query.limit.unwrap_or(20))
        .filter(|limit| (1..=50).contains(limit))
    else {
        return detail_error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid limit");
    };
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    result(
        state.store.list_terminal(terminal, limit).await,
        StatusCode::OK,
        &id,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    instance_id: Uuid,
    status: Status,
    connection: Option<Connection>,
}

async fn report(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
    input: Result<Json<Report>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(input)) = input else {
        return detail_error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid editor report");
    };
    if !matches!(
        input.status,
        Status::Active | Status::Closed | Status::Failed
    ) {
        return detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid editor report state",
        );
    }
    if input
        .connection
        .as_ref()
        .is_some_and(|c| c.len() > 9 || c.values().any(|value| value.chars().count() > 2048))
    {
        return detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid editor connection",
        );
    }
    let terminal = match require_terminal(&state.auth, &headers, &id).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    result(
        state
            .store
            .report(
                session,
                terminal,
                input.instance_id,
                input.status,
                input.connection,
            )
            .await,
        StatusCode::OK,
        &id,
    )
}

async fn ocr(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    Path(session): Path<Uuid>,
    request: Request,
) -> Response {
    if let Err(response) = operator(&state, request.headers(), Some(request.uri())) {
        return response;
    }
    let mut shutdown = state.shutdown.clone();
    tokio::select! {
        biased;
        _ = stopping(&mut shutdown) => detail_error(StatusCode::SERVICE_UNAVAILABLE, "Platform stopping"),
        response = run_ocr(&state, &id, session, request) => response,
    }
}

async fn run_ocr(state: &Context, id: &RequestId, session: Uuid, request: Request) -> Response {
    let (session, connection) = match state.store.detail(session).await {
        Ok(value) => value,
        Err(error) => return editor_error(error, id),
    };
    let Some((connection, target)) = connection
        .as_ref()
        .and_then(|c| Some((c, state.config.channel_target(c, "ocr")?)))
    else {
        return detail_error(
            StatusCode::CONFLICT,
            "当前终端未提供 OCR 测试。请重新连接手机",
        );
    };
    let Ok(body) = to_bytes(request.into_body(), OCR_MAX).await else {
        return detail_error(StatusCode::PAYLOAD_TOO_LARGE, "OCR 选区过大。请缩小区域");
    };
    if body.len() < 33 || !body.starts_with(b"\x89PNG\r\n\x1a\n") {
        return detail_error(StatusCode::UNPROCESSABLE_ENTITY, "OCR 测试需要 PNG 选区");
    }
    let response = if editor::reverse(connection) {
        state.hub.request(&session, "ocr", body).await
    } else {
        direct::ocr(state.config.ca.as_deref(), target, body).await
    };
    let Some(texts) = response.as_deref().ok().and_then(ocr_texts) else {
        return detail_error(
            StatusCode::BAD_GATEWAY,
            "OCR 测试失败。请检查终端模型后重试",
        );
    };
    reply(StatusCode::OK, json!({"texts": texts}))
}

fn ocr_texts(body: &[u8]) -> Option<Vec<String>> {
    let result: Value = serde_json::from_slice(body).ok()?;
    let texts = result.get("texts")?.as_array()?;
    Some(
        texts
            .iter()
            .take(200)
            .map(|value| match value {
                Value::String(text) => text.chars().take(1000).collect(),
                Value::Null => "None".to_owned(),
                Value::Bool(true) => "True".to_owned(),
                Value::Bool(false) => "False".to_owned(),
                value => value.to_string().chars().take(1000).collect(),
            })
            .collect(),
    )
}

fn ws_denied() -> Response {
    StatusCode::FORBIDDEN.into_response()
}

fn control_frame(channel: &str, body: &Bytes) -> bool {
    channel == "control" && matches!(body.len(), 14 | 32)
}

fn ticker(period: Duration) -> tokio::time::Interval {
    let mut ticks = interval_at(Instant::now() + period, period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticks
}

async fn authority_expires<F: Future<Output = bool> + Send>(
    period: Duration,
    mut authorized: impl FnMut() -> F + Send,
) {
    let mut checks = ticker(period);
    loop {
        checks.tick().await;
        if !authorized().await {
            break;
        }
    }
}

async fn send_close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = timeout(
        SEND,
        socket.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }))),
    )
    .await;
}

async fn stopping(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stopping| *stopping).await;
}

fn authorization(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

async fn terminal_is(state: &Context, credential: &str, terminal: Uuid) -> bool {
    matches!(state.auth.authenticate(credential).await, Ok(Some(id)) if id == terminal)
}

async fn browser_ws(
    State(state): State<Context>,
    Path((id, channel)): Path<(Uuid, String)>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let cookie = admin::cookie(&headers).to_owned();
    if *state.shutdown.borrow()
        || !CHANNELS.contains(&channel.as_str())
        || headers.contains_key(header::AUTHORIZATION)
        || !headers
            .get(header::ORIGIN)
            .and_then(|o| o.to_str().ok())
            .is_some_and(|origin| {
                state
                    .browser_origins
                    .iter()
                    .any(|allowed| allowed == origin)
            })
        || !state.admin.valid(&cookie)
    {
        return ws_denied();
    }
    let Ok((session, Some(connection))) = state.store.detail(id).await else {
        return ws_denied();
    };
    let ws = ws.max_message_size(MAX_FRAME).max_frame_size(MAX_FRAME);
    let token = state.tasks.token();
    if editor::reverse(&connection) {
        let Some(peer) = state.hub.claim(&session, &channel) else {
            return ws_denied();
        };
        ws.on_upgrade(move |socket| async move {
            let _token = token;
            reverse::browser(socket, peer, state, cookie, channel).await;
        })
    } else {
        let Some(target) = state
            .config
            .channel_target(&connection, &channel)
            .map(str::to_owned)
        else {
            return ws_denied();
        };
        ws.on_upgrade(move |socket| async move {
            let _token = token;
            direct::relay(socket, state, cookie, channel, target).await;
        })
    }
}

#[derive(Deserialize)]
struct Instance {
    instance_id: Uuid,
}

async fn uplink_ws(
    State(state): State<Context>,
    Path((id, channel)): Path<(Uuid, String)>,
    Query(query): Query<Instance>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if *state.shutdown.borrow()
        || !UPLINKS.contains(&channel.as_str())
        || headers.contains_key(header::ORIGIN)
    {
        return ws_denied();
    }
    let credential = authorization(&headers).to_owned();
    let Ok(Some(terminal)) = state.auth.authenticate(&credential).await else {
        return ws_denied();
    };
    let Ok((session, Some(connection))) = state.store.detail(id).await else {
        return ws_denied();
    };
    if session.terminal_id != terminal
        || session.instance != Some(query.instance_id)
        || !editor::reverse(&connection)
    {
        return ws_denied();
    }
    let Some(peer) = state.hub.open(&session, channel) else {
        return ws_denied();
    };
    let token = state.tasks.token();
    ws.max_message_size(MAX_FRAME)
        .max_frame_size(MAX_FRAME)
        .on_upgrade(move |socket| async move {
            let _token = token;
            reverse::uplink(socket, peer, state, session, credential).await;
        })
}

async fn reachability_ws(
    State(state): State<Context>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if *state.shutdown.borrow() || headers.contains_key(header::ORIGIN) {
        return ws_denied();
    }
    let credential = authorization(&headers).to_owned();
    let Ok(Some(terminal)) = state.auth.authenticate(&credential).await else {
        return ws_denied();
    };
    let token = state.tasks.token();
    let shutdown = state.shutdown.clone();
    ws.max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| async move {
            let _token = token;
            let credential: Arc<str> = credential.into();
            let auth = state.auth;
            let revoked = authority_expires(REACH_AUTH_CHECK, move || {
                let auth = auth.clone();
                let credential = credential.clone();
                async move {
                    matches!(auth.authenticate(&credential).await, Ok(Some(id)) if id == terminal)
                }
            });
            reachability(socket, shutdown, revoked).await;
        })
}

async fn reachability(
    mut socket: WebSocket,
    mut shutdown: watch::Receiver<bool>,
    revoked: impl Future<Output = ()> + Send,
) {
    let mut pulses = tokio::time::interval(REACH_INTERVAL);
    pulses.set_missed_tick_behavior(MissedTickBehavior::Skip);
    tokio::pin!(revoked);
    let (code, reason) = loop {
        tokio::select! {
            biased;
            _ = stopping(&mut shutdown) => break (1001, "platform stopping"),
            _ = &mut revoked => break (1008, "terminal authority expired"),
            _ = pulses.tick() => if !matches!(timeout(SEND, socket.send(
                Message::Text("al1s-reachability-v1".into())
            )).await, Ok(Ok(()))) {
                break (1008, "");
            },
            input = socket.recv() => match input {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                Some(Ok(Message::Text(_) | Message::Binary(_))) => break (1008, "receive-only channel"),
                _ => return,
            },
        }
    };
    send_close(&mut socket, code, reason).await;
}
