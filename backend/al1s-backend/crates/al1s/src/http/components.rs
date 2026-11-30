use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::get};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{AdminSessions, no_store, reply, require_admin};
use crate::inventory::ComponentInventory;

#[derive(Clone)]
struct InventoryHttpState {
    admin: Arc<AdminSessions>,
    inventory: ComponentInventory,
}

#[derive(Deserialize)]
struct PageInput {
    limit: Option<usize>,
    cursor: Option<Uuid>,
}

async fn list(
    State(state): State<InventoryHttpState>,
    headers: HeaderMap,
    input: Result<Query<PageInput>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Err(response) = require_admin(&state.admin, &headers) {
        return response;
    }
    let Ok(Query(input)) = input else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"code":"component_invalid_page"}),
        );
    };
    let limit = input.limit.unwrap_or(20);
    if !(1..=20).contains(&limit) {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"code":"component_invalid_page"}),
        );
    }
    match state.inventory.list(limit, input.cursor).await {
        Ok(page) => no_store(Json(page).into_response()),
        Err(_) => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"code":"component_inventory_unavailable"}),
        ),
    }
}

pub fn inventory_routes(admin: Arc<AdminSessions>, inventory: ComponentInventory) -> Router {
    Router::new()
        .route("/api/v1/components/inventory", get(list))
        .with_state(InventoryHttpState { admin, inventory })
}
