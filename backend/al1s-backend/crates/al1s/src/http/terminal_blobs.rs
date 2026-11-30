use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use sqlx::PgPool;
use uuid::Uuid;

use super::{RequestId, database_error, error_response, internal_error, reply};
use crate::storage::Storage;
use crate::terminal_blobs::{RANGE_LIMIT, TerminalBlobs};

#[derive(Clone)]
struct BlobState {
    blobs: TerminalBlobs,
    storage: Storage,
}

pub(crate) fn terminal_blob_routes(database: PgPool, storage: Storage) -> Router {
    Router::new()
        .route("/api/v1/terminal/blobs/{blob_id}", get(blob).head(blob))
        .with_state(BlobState {
            blobs: TerminalBlobs::new(database),
            storage,
        })
}

async fn blob(
    State(state): State<BlobState>,
    Path(blob_id): Path<String>,
    Extension(id): Extension<RequestId>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Ok(blob_id) = blob_id.parse::<Uuid>() else {
        return reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({"detail": [{
                "type": "uuid_parsing", "loc": ["path", "blob_id"],
                "msg": "Input should be a valid UUID", "input": blob_id,
            }]}),
        );
    };
    let range = if method == Method::GET {
        let Some(range) = headers
            .get(header::RANGE)
            .and_then(|r| r.to_str().ok())
            .and_then(parse_range)
        else {
            return error_response(
                StatusCode::BAD_REQUEST,
                "blob_range_required",
                "A single explicit bytes=start-end Range header is required",
                &id,
            );
        };
        Some(range)
    } else {
        None
    };
    let credential = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let terminal = match state.blobs.authenticate(credential).await {
        Ok(Some(terminal)) => terminal,
        Ok(None) => {
            return error_response(
                StatusCode::UNAUTHORIZED,
                "invalid_terminal_credential",
                "Terminal credential is invalid",
                &id,
            );
        }
        Err(error) => return database_error(error, &id),
    };
    let blob = match state.blobs.authorized(terminal, blob_id).await {
        Ok(Some(blob)) => blob,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "terminal_blob_not_found",
                "Terminal Blob not found",
                &id,
            );
        }
        Err(error) => return database_error(error, &id),
    };
    let mut response = if let Some((start, end)) = range {
        if end < start || end >= blob.size_bytes {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_blob_range",
                "Requested Blob range is invalid",
                &id,
            );
        }
        let size = end - start + 1;
        if size > RANGE_LIMIT as i64 {
            return error_response(
                StatusCode::BAD_REQUEST,
                "blob_range_too_large",
                "Blob ranges must not exceed 4194304 bytes",
                &id,
            );
        }
        let Ok(bytes) = state.storage.get_range(&blob.object_key, start, end).await else {
            return internal_error(&id);
        };
        let mut response = (StatusCode::PARTIAL_CONTENT, bytes).into_response();
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{}", blob.size_bytes))
                .expect("numeric content range"),
        );
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(size));
        response
    } else {
        let mut response = StatusCode::OK.into_response();
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(blob.size_bytes));
        response
    };
    let Ok(content_type) = HeaderValue::from_str(&blob.media_type) else {
        return internal_error(&id);
    };
    let Ok(checksum) = HeaderValue::from_str(&blob.checksum) else {
        return internal_error(&id);
    };
    let Ok(etag) = HeaderValue::from_str(&format!("\"sha256:{}\"", blob.checksum)) else {
        return internal_error(&id);
    };
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response.headers_mut().insert("x-content-sha256", checksum);
    response.headers_mut().insert(header::ETAG, etag);
    response
}

pub(crate) fn parse_range(value: &str) -> Option<(i64, i64)> {
    fn bound(value: &str) -> Option<i64> {
        if value.is_empty()
            || (value.len() > 1 && value.starts_with('0'))
            || !value.bytes().all(|c| c.is_ascii_digit())
        {
            None
        } else {
            // A syntactically valid oversized bound is still an invalid range.
            Some(value.parse().unwrap_or(i64::MAX))
        }
    }
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    Some((bound(start)?, bound(end)?))
}
