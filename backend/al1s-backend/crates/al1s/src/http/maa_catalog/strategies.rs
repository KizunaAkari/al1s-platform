use super::*;
use crate::maa_catalog::StrategyDefinition;

pub(super) fn routes() -> Router<Context> {
    Router::new()
        .route("/api/v1/maa/strategies", get(list).post(create))
        .route(
            "/api/v1/maa/strategies/{strategy_id}",
            get(details).patch(rename).delete(retire),
        )
        .route("/api/v1/maa/strategies/{strategy_id}/definition", put(save))
        .route(
            "/api/v1/maa/strategies/{strategy_id}/edit-definition",
            get(edit_definition),
        )
        .route(
            "/api/v1/maa/strategies/{strategy_id}/versions",
            get(versions),
        )
        .route(
            "/api/v1/maa/strategies/{strategy_id}/versions/{version_id}",
            get(version),
        )
}

#[derive(Deserialize)]
struct NewStrategy {
    application_id: Uuid,
    name: String,
    #[serde(flatten)]
    definition: StrategyDefinition,
}

async fn create(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    body: Result<Json<NewStrategy>, JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let Ok(Json(body)) = body else {
        return invalid();
    };
    if !(1..=255).contains(&body.name.chars().count()) {
        return invalid();
    }
    mutation_reply(
        &id,
        state
            .store
            .create_strategy(
                body.application_id,
                &body.name,
                body.definition,
                key,
                correlation(&id),
            )
            .await,
        Output::StrategyCreated,
    )
}

async fn save(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<StrategyDefinition>, JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let (Ok(Path(strategy)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    let version = match expected(&headers, &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    mutation_reply(
        &id,
        state
            .store
            .save_strategy(strategy, version, body, key, correlation(&id))
            .await,
        Output::StrategySaved,
    )
}

async fn rename(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<Rename>, JsonRejection>,
) -> Response {
    let key = match write_key(&state.admin, &headers, &uri) {
        Ok(key) => key,
        Err(error) => return error,
    };
    let (Ok(Path(strategy)), Ok(Json(body))) = (path, body) else {
        return invalid();
    };
    if !(1..=255).contains(&body.name.chars().count()) {
        return invalid();
    }
    let version = match expected(&headers, &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    mutation_reply(
        &id,
        state
            .store
            .rename_strategy(strategy, version, &body.name, key, correlation(&id))
            .await,
        Output::Script,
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
    let Ok(Path(strategy)) = path else {
        return invalid();
    };
    let version = match expected(&headers, &id) {
        Ok(version) => version,
        Err(error) => return error,
    };
    mutation_reply(
        &id,
        state
            .store
            .delete_strategy(strategy, version, key, correlation(&id))
            .await,
        Output::Plain,
    )
}

async fn list(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    query: Result<Query<ApplicationPage>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Query(query)) = query else {
        return invalid();
    };
    let Some(limit) = limit(query.limit, 200) else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state
            .store
            .strategies(query.application_id, query.after_id, limit)
            .await,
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
    let Ok(Path(strategy)) = path else {
        return invalid();
    };
    match state.store.strategy(strategy).await {
        Ok(strategy) => {
            let mut result = reply(StatusCode::OK, strategy.view(true));
            tag(&mut result, i64::from(strategy.row_version));
            result
        }
        Err(error) => response(&id, StatusCode::OK, Err(error)),
    }
}

async fn edit_definition(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path(strategy)) = path else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.strategy_edit_definition(strategy).await,
    )
}

#[derive(Deserialize)]
struct Versions {
    after_revision: Option<i64>,
    limit: Option<u8>,
}

async fn versions(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<Versions>, QueryRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let (Ok(Path(strategy)), Ok(Query(query))) = (path, query) else {
        return invalid();
    };
    let Some(limit) = limit(query.limit, 200) else {
        return invalid();
    };
    if query.after_revision.is_some_and(|revision| revision < 1) {
        return invalid();
    }
    response(
        &id,
        StatusCode::OK,
        state
            .store
            .strategy_versions(strategy, query.after_revision, limit)
            .await,
    )
}

async fn version(
    State(state): State<Context>,
    Extension(id): Extension<RequestId>,
    headers: HeaderMap,
    path: Result<Path<(Uuid, Uuid)>, PathRejection>,
) -> Response {
    if let Err(error) = require_admin(&state.admin, &headers) {
        return error;
    }
    let Ok(Path((strategy, version))) = path else {
        return invalid();
    };
    response(
        &id,
        StatusCode::OK,
        state.store.strategy_version(strategy, version).await,
    )
}
