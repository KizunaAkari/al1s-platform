use axum::{body::to_bytes, extract::Request, routing::delete};

use crate::maa_catalog::application_icon::{MAX_UPLOAD_BYTES, UPLOAD_SIZE, normalize};

use super::*;

pub(super) fn routes() -> Router<Context> {
    Router::new()
        .route("/api/v1/maa/applications", get(list))
        .route(
            "/api/v1/maa/applications/{application_id}",
            get(details).patch(rename).delete(retire),
        )
        .route(
            "/api/v1/maa/applications/{application_id}/delete-preview",
            get(delete_preview),
        )
        .route(
            "/api/v1/maa/applications/{application_id}/icon",
            put(upload_icon).delete(delete_icon),
        )
        .route(
            "/api/v1/maa/applications/{application_id}/actions",
            get(actions),
        )
        .route(
            "/api/v1/maa/applications/{application_id}/devices",
            get(application_devices).post(bind),
        )
        .route(
            "/api/v1/maa/applications/{application_id}/devices/{device_id}",
            delete(unbind),
        )
        .route(
            "/api/v1/maa/devices/{device_id}/applications",
            get(device_applications),
        )
}

async fn list(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<Page>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(page)) = query else {
        return invalid();
    };
    let Some(limit) = limit(page.limit, 200) else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.applications(page.after_id, limit).await,
    )
}

async fn details(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(app)) = path else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.application_details(app).await,
    )
}

async fn actions(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(app)) = path else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.application_actions(app).await,
    )
}

async fn delete_preview(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(app)) = path else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.application_delete_preview(app).await,
    )
}

#[derive(Deserialize)]
struct RenameApplication {
    display_name: String,
}

async fn rename(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<RenameApplication>, JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let (Ok(Path(app)), Ok(Json(input))) = (path, body) else {
        return invalid();
    };
    if !(1..=255).contains(&input.display_name.chars().count()) {
        return invalid();
    }
    let version = match expected(&headers, &id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    mutation_reply(
        &id,
        state
            .store
            .rename_application(app, version, &input.display_name, key, correlation(&id))
            .await,
        Output::Application,
    )
}

async fn retire(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let Ok(Path(app)) = path else {
        return invalid();
    };
    let version = match expected(&headers, &id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    mutation_reply(
        &id,
        state
            .store
            .delete_application(app, version, key, correlation(&id))
            .await,
        Output::Plain,
    )
}

async fn delete_icon(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let Ok(Path(app)) = path else {
        return invalid();
    };
    let version = match expected(&headers, &id) {
        Ok(value) => value,
        Err(error) => return error,
    };
    mutation_reply(
        &id,
        state
            .store
            .set_application_icon(app, version, None, key, correlation(&id))
            .await,
        Output::Application,
    )
}

async fn upload_icon(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    path: Result<Path<Uuid>, PathRejection>,
    request: Request,
) -> Response {
    let key = match write_key(&state.admin, request.headers(), request.uri()) {
        Ok(key) => key.to_owned(),
        Err(error) => return error,
    };
    let Ok(Path(app)) = path else {
        return invalid();
    };
    let version = match expected(request.headers(), &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    let Ok(body) = to_bytes(request.into_body(), MAX_UPLOAD_BYTES).await else {
        return response(&id, StatusCode::OK, Err(UPLOAD_SIZE));
    };
    let icon = match tokio::task::spawn_blocking(move || normalize(&body)).await {
        Ok(Ok(icon)) => icon,
        Ok(Err(error)) => return response(&id, StatusCode::OK, Err(error)),
        Err(_) => return internal_error(&id),
    };
    mutation_reply(
        &id,
        state
            .store
            .set_application_icon(app, version, Some(icon), &key, correlation(&id))
            .await,
        Output::Application,
    )
}

async fn application_devices(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(app)) = path else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.application_devices(app).await,
    )
}

async fn device_applications(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(device)) = path else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.device_applications(device).await,
    )
}

#[derive(Deserialize)]
struct DeviceBinding {
    device_id: Uuid,
}

async fn bind(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<DeviceBinding>, JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let (Ok(Path(app)), Ok(Json(input))) = (path, body) else {
        return invalid();
    };
    mutation_reply(
        &id,
        state
            .store
            .change_binding(app, input.device_id, true, key)
            .await,
        Output::ApplicationDevice,
    )
}

async fn unbind(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let Ok(Path((app, device))) = path else {
        return invalid();
    };
    mutation_reply(
        &id,
        state.store.change_binding(app, device, false, key).await,
        Output::Plain,
    )
}
