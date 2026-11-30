use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State, rejection::JsonRejection};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::Utc;
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use uuid::Uuid;

use super::{RequestId, database_error, error_response, internal_error, no_store, reply};
use crate::artifacts::{Artifact, Create, Error, Uploads};
use crate::retained_logs::{Level, LocalLog};
use crate::storage::{ArtifactError, PresignedUpload, Storage};
use crate::terminal_blobs::TerminalBlobs;

const ROOT: &str = "/api/v1/terminal/artifacts/uploads";
const COMPLETE_SLOTS: usize = 2;
const BUSY: Error = Error::Conflict("artifact_completion_busy", "Artifact verification is busy");

#[derive(Clone)]
struct ArtifactState {
    auth: TerminalBlobs,
    uploads: Uploads,
    completing: Arc<Mutex<BTreeSet<Uuid>>>,
    queue: mpsc::Sender<(Uuid, Uuid)>,
}

pub(crate) struct CompletionWorker {
    uploads: Uploads,
    completing: Arc<Mutex<BTreeSet<Uuid>>>,
    receive: mpsc::Receiver<(Uuid, Uuid)>,
}

pub(crate) fn artifact_routes(pool: PgPool, storage: Storage) -> (Router, CompletionWorker) {
    let uploads = Uploads::new(pool.clone(), storage);
    let completing: Arc<Mutex<BTreeSet<Uuid>>> = Arc::default();
    let (queue, receive) = mpsc::channel(COMPLETE_SLOTS);
    let app = Router::new()
        .route(ROOT, post(create))
        .route(
            "/api/v1/terminal/artifacts/uploads/{artifact_id}",
            get(status),
        )
        .route(
            "/api/v1/terminal/artifacts/uploads/{artifact_id}/complete",
            post(complete),
        )
        .with_state(ArtifactState {
            auth: TerminalBlobs::new(pool),
            uploads: uploads.clone(),
            completing: completing.clone(),
            queue,
        });
    (
        app,
        CompletionWorker {
            uploads,
            completing,
            receive,
        },
    )
}

impl CompletionWorker {
    pub(crate) async fn run(
        mut self,
        mut shutdown: watch::Receiver<bool>,
        logs: mpsc::Sender<LocalLog>,
    ) {
        let mut tasks = JoinSet::new();
        while !*shutdown.borrow() {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tasks.join_next(), if !tasks.is_empty() => (),
                queued = self.receive.recv(), if tasks.len() < COMPLETE_SLOTS => {
                    let Some((terminal, artifact)) = queued else { break; };
                    let uploads = self.uploads.clone();
                    let completing = self.completing.clone();
                    let logs = logs.clone();
                    tasks.spawn(async move {
                        if uploads.complete(terminal, artifact).await.is_err() {
                            let _ = logs.try_send(LocalLog {
                                occurred_at: Utc::now(), level: Level::Warning,
                                message: "artifact_completion_retry_required".to_owned(),
                            });
                        }
                        completing.lock().expect("artifact completion lock").remove(&artifact);
                    });
                }
            }
        }
        // In-flight artifacts retain their original upload identity and any
        // persisted candidate cleanup job. A terminal can retry completion.
        tasks.shutdown().await;
    }
}

impl ArtifactState {
    fn processing(&self, id: Uuid) -> bool {
        self.completing
            .lock()
            .expect("artifact completion lock")
            .contains(&id)
    }

    fn enqueue(&self, terminal: Uuid, id: Uuid) -> Result<(), Error> {
        let mut pending = self.completing.lock().expect("artifact completion lock");
        if pending.contains(&id) {
            return Ok(());
        }
        if pending.len() >= COMPLETE_SLOTS {
            return Err(BUSY);
        }
        pending.insert(id);
        if self.queue.try_send((terminal, id)).is_err() {
            pending.remove(&id);
            return Err(BUSY);
        }
        Ok(())
    }

    async fn terminal(&self, headers: &HeaderMap, id: &RequestId) -> Result<Uuid, Response> {
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        match self.auth.authenticate(bearer).await {
            Ok(Some(terminal)) => Ok(terminal),
            Ok(None) => Err(error_response(
                StatusCode::UNAUTHORIZED,
                "invalid_terminal_credential",
                "Terminal credential is invalid",
                id,
            )),
            Err(error) => Err(database_error(error, id)),
        }
    }
}

#[derive(Serialize)]
struct WireResponse {
    #[serde(flatten)]
    artifact: Artifact,
    upload: Option<PresignedUpload>,
    processing: bool,
}

async fn create(
    State(state): State<ArtifactState>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
    body: Result<Json<Create>, JsonRejection>,
) -> Response {
    let Some(key) = headers.get("idempotency-key").and_then(|v| v.to_str().ok()) else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":[
                {"type":"missing", "loc":["header","Idempotency-Key"], "msg":"Field required", "input":null}
            ]}),
        );
    };
    let Ok(Json(body)) = body else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":[
                {"type":"value_error", "loc":["body"], "msg":"Invalid artifact upload request"}
            ]}),
        );
    };
    let terminal = match state.terminal(&headers, &request).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    let artifact = match state.uploads.create(terminal, key, body).await {
        Ok(artifact) => artifact,
        Err(error) => return fault(error, &request),
    };
    let processing = state.processing(artifact.artifact_id);
    let upload = if processing {
        None
    } else {
        match state.uploads.instructions(&artifact).await {
            Ok(upload) => upload,
            Err(error) => return fault(error, &request),
        }
    };
    respond(StatusCode::CREATED, artifact, upload, processing)
}

async fn status(
    State(state): State<ArtifactState>,
    Path(artifact): Path<String>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let Ok(id) = artifact.parse() else {
        return invalid_id(artifact);
    };
    let terminal = match state.terminal(&headers, &request).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    match state.uploads.get(terminal, id).await {
        Ok(artifact) => respond(StatusCode::OK, artifact, None, state.processing(id)),
        Err(error) => fault(error, &request),
    }
}

async fn complete(
    State(state): State<ArtifactState>,
    Path(artifact): Path<String>,
    Extension(request): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let Ok(id) = artifact.parse() else {
        return invalid_id(artifact);
    };
    let terminal = match state.terminal(&headers, &request).await {
        Ok(terminal) => terminal,
        Err(response) => return response,
    };
    if headers
        .get("prefer")
        .is_some_and(|value| value == "respond-async")
    {
        let artifact = match state.uploads.get(terminal, id).await {
            Ok(artifact) => artifact,
            Err(error) => return fault(error, &request),
        };
        if artifact.ready() {
            return respond(StatusCode::OK, artifact, None, false);
        }
        if let Err(error) = state.enqueue(terminal, id) {
            return fault(error, &request);
        }
        let mut response = respond(StatusCode::ACCEPTED, artifact, None, true);
        response.headers_mut().insert(
            header::LOCATION,
            HeaderValue::from_str(&format!("{ROOT}/{id}")).expect("valid artifact route"),
        );
        response
    } else {
        match state.uploads.complete(terminal, id).await {
            Ok(artifact) => respond(StatusCode::OK, artifact, None, false),
            Err(error) => fault(error, &request),
        }
    }
}

fn invalid_id(value: String) -> Response {
    reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail":[
            {"type":"uuid_parsing", "loc":["path","artifact_id"], "msg":"Input should be a valid UUID", "input":value}
        ]}),
    )
}

fn respond(
    status: StatusCode,
    artifact: Artifact,
    upload: Option<PresignedUpload>,
    processing: bool,
) -> Response {
    use axum::response::IntoResponse;
    no_store(
        (
            status,
            Json(WireResponse {
                artifact,
                upload,
                processing,
            }),
        )
            .into_response(),
    )
}

fn fault(error: Error, id: &RequestId) -> Response {
    match error {
        Error::Invalid(code, message) => error_response(StatusCode::BAD_REQUEST, code, message, id),
        Error::Conflict(code, message) => error_response(StatusCode::CONFLICT, code, message, id),
        Error::Missing(code, message) => error_response(StatusCode::NOT_FOUND, code, message, id),
        Error::Database(error) => database_error(error, id),
        Error::Storage(ArtifactError::Mismatch(message)) => error_response(
            StatusCode::CONFLICT,
            "artifact_upload_mismatch",
            message,
            id,
        ),
        Error::Storage(_) => internal_error(id),
    }
}
