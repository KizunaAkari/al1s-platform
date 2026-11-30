use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Serialize;
use serde_json::json;

use super::{AppState, RequestId};
use crate::http::{reply, require_admin};

#[derive(Serialize)]
struct Module {
    id: &'static str,
    title: &'static str,
    routes: &'static [&'static str],
    data_owner: &'static str,
    ui_complete: bool,
}

const MODULES: [Module; 4] = [
    Module {
        id: "platform",
        title: "平台基础",
        routes: &["/", "/maintenance"],
        data_owner: "platform",
        ui_complete: false,
    },
    Module {
        id: "maa",
        title: "Maa自动化",
        routes: &["/terminals", "/tasks", "/scripts", "/editor"],
        data_owner: "maa",
        ui_complete: false,
    },
    Module {
        id: "information",
        title: "信息管理",
        routes: &["/notifications", "/bots"],
        data_owner: "information",
        ui_complete: false,
    },
    Module {
        id: "lineup",
        title: "阵容识别",
        routes: &["/lineup"],
        data_owner: "lineup",
        ui_complete: true,
    },
];

pub(super) async fn info(
    State(state): State<AppState>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    reply(
        StatusCode::OK,
        json!({
            "service": &*state.service,
            "version": &*state.version,
            "environment": &*state.environment,
            "modules": MODULES.map(|module| module.id),
            "request_id": id.0.to_str().unwrap_or_default(),
        }),
    )
}

pub(super) async fn modules(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    reply(StatusCode::OK, json!(MODULES))
}
