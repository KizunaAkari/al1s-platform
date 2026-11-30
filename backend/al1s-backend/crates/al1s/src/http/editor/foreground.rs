use super::*;
use crate::http::maa_catalog::{Output, mutation_reply, write_key};
use crate::http::quick_tests::response;
use crate::http::terminals::correlation;
use crate::maa_catalog::application_icon::{MAX_UPLOAD_BYTES, normalize};
use crate::quick_tests::Error;

pub(super) async fn get(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<Device>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(device)) = query else {
        return detail_error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid device id");
    };
    match probe(&state, &id, device.device_id).await {
        Ok(package) => reply(StatusCode::OK, json!({"package_name":package})),
        Err(error) => error,
    }
}

pub(super) async fn probe(
    state: &Context,
    id: &RequestId,
    device: Uuid,
) -> Result<String, Response> {
    let reject = |status, code, message| {
        response(id, StatusCode::OK, Err(Error::maa(status, code, message)))
    };
    let (session, connection) = active_session(state, id, device).await?;
    let mut shutdown = state.shutdown.clone();
    let observed = async {
        if connection.as_ref().is_some_and(editor::reverse) {
            return Ok(state
                .hub
                .request(&session, "foreground", Bytes::from_static(b"open"))
                .await);
        }
        let target = connection
            .as_ref()
            .and_then(|connection| state.config.channel_target(connection, "foreground"))
            .ok_or_else(|| {
                reject(
                    409,
                    "foreground_probe_unavailable",
                    "终端暂不支持安全的前台应用查询",
                )
            })?;
        Ok(direct::binary_probe(
            state.config.ca.as_deref(),
            target,
            1024,
            Duration::from_secs(15),
            None,
        )
        .await)
    };
    let payload = tokio::select! {
        biased;
        _ = stopping(&mut shutdown) => Err(()),
        observed = observed => observed?,
    };
    payload
        .as_deref()
        .ok()
        .and_then(package_name)
        .ok_or_else(|| {
            if connection.as_ref().is_some_and(editor::reverse) {
                reject(503, "foreground_probe_failed", "无法确认当前前台应用")
            } else {
                reject(
                    503,
                    "foreground_probe_failed",
                    "无法确认当前前台应用, 请检查手机与终端连接",
                )
            }
        })
}

async fn active_session(
    state: &Context,
    id: &RequestId,
    device: Uuid,
) -> Result<(Session, Option<Connection>), Response> {
    let reject = |code, message| response(id, StatusCode::OK, Err(Error::maa(409, code, message)));
    let Some(active) = state
        .store
        .current(device)
        .await
        .map_err(|err| editor_error(err, id))?
        .filter(|session| session.status == Status::Active)
    else {
        return Err(reject(
            "editor_session_required",
            "请先连接该手机的视频会话",
        ));
    };
    let (session, connection) = state
        .store
        .detail(active.session_id)
        .await
        .map_err(|err| editor_error(err, id))?;
    if session.device_id != device || session.status != Status::Active {
        return Err(reject("editor_session_changed", "手机会话已改变, 请重试"));
    }
    Ok((session, connection))
}

async fn application_icon(
    state: &Context,
    id: &RequestId,
    device: Uuid,
    package: &str,
) -> Option<Vec<u8>> {
    let (session, connection) = active_session(state, id, device).await.ok()?;
    let connection = connection?;
    let request = Bytes::copy_from_slice(package.as_bytes());
    let mut shutdown = state.shutdown.clone();
    let payload = tokio::select! {
        biased;
        _ = stopping(&mut shutdown) => return None,
        observed = async {
            if editor::reverse(&connection) {
                state.hub.request(&session,"app_icon",request).await.ok()
            } else {
                let target = state.config.channel_target(&connection,"app_icon")?;
                direct::binary_probe(state.config.ca.as_deref(),target,MAX_UPLOAD_BYTES,Duration::from_secs(20),Some(request)).await.ok()
            }
        } => observed?,
    };
    tokio::task::spawn_blocking(move || normalize(&payload))
        .await
        .ok()?
        .ok()
}

#[derive(Deserialize)]
pub(super) struct DraftRequest {
    device_id: Uuid,
    name: Option<String>,
}

pub(super) async fn create_script(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    input: Result<Json<DraftRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(err) => return err,
    };
    let Ok(Json(input)) = input else {
        return detail_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid Maa script request",
        );
    };
    if input
        .name
        .as_ref()
        .is_some_and(|name| name.chars().count() > 255)
    {
        return detail_error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid Maa script name");
    }
    let package = match probe(&state, &id, input.device_id).await {
        Ok(package) => package,
        Err(err) => return err,
    };
    let icon = match state
        .catalog
        .needs_application_icon(input.device_id, &package)
        .await
    {
        Ok(true) => application_icon(&state, &id, input.device_id, &package).await,
        Ok(false) => None,
        Err(err) => return response(&id, StatusCode::OK, Err(err)),
    };
    let result = state
        .catalog
        .create_editor_script(
            input.device_id,
            &package,
            input.name.as_deref(),
            icon,
            key,
            correlation(&id),
        )
        .await;
    mutation_reply(&id, result, Output::Plain)
}

#[derive(Deserialize)]
struct Foreground {
    package_name: String,
}

pub(super) fn package_name(body: &[u8]) -> Option<String> {
    let Foreground { package_name } = serde_json::from_slice(body).ok()?;
    let valid = package_name.contains('.')
        && package_name.split('.').all(|part| {
            let mut bytes = part.bytes();
            bytes
                .next()
                .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
    valid.then_some(package_name)
}
