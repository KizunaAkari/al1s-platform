mod admin;
mod appearance;
mod artifacts;
mod bot_control;
mod bot_proxy;
mod bot_rules;
mod bot_services;
mod bot_updates;
mod component_operations;
mod component_releases;
mod components;
mod device_paths;
mod editor;
mod frontend;
mod lineup;
mod linux_releases;
mod logs;
mod maa_archive;
mod maa_catalog;
mod maa_images;
mod maintenance;
mod notifications;
mod quick_tests;
mod target_devices;
mod task_media;
mod terminal_blobs;
mod terminal_delivery;
mod terminal_maintenance;
mod terminal_mqtt;
mod terminals;
mod work;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

pub use admin::AdminSessions;
pub(crate) use appearance::appearance_routes;
pub(crate) use artifacts::artifact_routes;
pub(crate) use bot_control::bot_control_routes;
pub(crate) use bot_proxy::bot_proxy_routes;
pub(crate) use bot_rules::bot_rule_routes;
pub(crate) use bot_services::bot_service_routes;
pub(crate) use bot_updates::bot_update_routes;
pub(crate) use component_operations::component_operation_routes;
pub(crate) use component_releases::component_release_routes;
pub use components::inventory_routes;
pub(crate) use device_paths::device_path_routes;
pub(crate) use editor::editor_routes;
pub use frontend::serve_frontend;
pub(crate) use lineup::lineup_routes;
pub(crate) use linux_releases::linux_release_routes;
pub(crate) use maa_archive::maa_archive_routes;
pub(crate) use maa_catalog::maa_catalog_routes;
pub(crate) use maa_images::maa_image_routes;
pub(crate) use maintenance::maintenance_routes;
pub(crate) use notifications::notification_routes;
pub(crate) use quick_tests::quick_test_routes;
pub(crate) use target_devices::target_device_routes;
pub(crate) use task_media::task_media_routes;
pub(crate) use terminal_blobs::terminal_blob_routes;
pub(crate) use terminal_delivery::delivery_routes;
pub(crate) use terminal_maintenance::terminal_maintenance_routes;
pub(crate) use terminal_mqtt::mqtt_routes;
pub(crate) use terminals::terminal_routes;
pub(crate) use work::work_routes;

#[derive(Clone)]
pub(crate) struct RequestId(pub HeaderValue);

#[derive(Clone)]
struct LogHttpState {
    admin: Arc<AdminSessions>,
    volume: PathBuf,
}

pub fn operations_routes(admin: Arc<AdminSessions>, log_volume: PathBuf) -> Router {
    admin::router(admin.clone()).merge(logs::router(LogHttpState {
        admin,
        volume: log_volume,
    }))
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn reply(status: StatusCode, json: Value) -> Response {
    no_store((status, axum::Json(json)).into_response())
}

pub(crate) fn require_admin(admin: &AdminSessions, headers: &HeaderMap) -> Result<(), Response> {
    if admin.valid(admin::cookie(headers)) {
        Ok(())
    } else {
        Err(admin::error(
            StatusCode::UNAUTHORIZED,
            "admin_login_required",
        ))
    }
}

async fn require_terminal(
    auth: &crate::terminal_blobs::TerminalBlobs,
    headers: &HeaderMap,
    request: &RequestId,
) -> Result<uuid::Uuid, Response> {
    let credential = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match auth.authenticate(credential).await {
        Ok(Some(terminal)) => Ok(terminal),
        Ok(None) => Err(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_terminal_credential",
            "Terminal credential is invalid",
            request,
        )),
        Err(error) => Err(database_error(error, request)),
    }
}

fn database_error(error: sqlx::Error, id: &RequestId) -> Response {
    if matches!(error, sqlx::Error::PoolTimedOut)
        || error
            .as_database_error()
            .is_some_and(|db| matches!(db.code().as_deref(), Some("57014" | "55P03")))
    {
        let mut response = error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "database_busy",
            "数据库繁忙, 请稍后刷新核对结果并重试原操作。",
            id,
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        response
    } else {
        internal_error(id)
    }
}

fn internal_error(id: &RequestId) -> Response {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "Unexpected server error",
        id,
    )
}

fn error_response(status: StatusCode, code: &str, message: &str, id: &RequestId) -> Response {
    reply(
        status,
        json!({"code": code, "message": message, "request_id": id.0.to_str().unwrap_or("unknown")}),
    )
}
