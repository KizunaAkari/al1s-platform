use std::{io::Cursor, sync::Arc};

use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use image::{ImageDecoder, ImageFormat, ImageReader};
use serde_json::json;

use super::{AdminSessions, admin, no_store, reply, require_admin};
use crate::storage::{ArtifactError, Storage};

const BACKGROUND: &str = "platform/appearance/login-background";
const MAX_BYTES: usize = 8 * 1024 * 1024;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/appearance_http.rs"]
mod tests;

#[derive(Clone)]
struct Appearance {
    storage: Storage,
    admin: Arc<AdminSessions>,
}

pub(crate) fn appearance_routes(storage: Storage, admin: Arc<AdminSessions>) -> Router {
    Router::new()
        .route(
            "/api/v1/appearance/login-background",
            get(background).put(upload),
        )
        .with_state(Appearance { storage, admin })
}

fn error(status: StatusCode, detail: &'static str) -> Response {
    reply(status, json!({"detail":detail}))
}

fn media_type(candidate: &str) -> Option<&'static str> {
    match candidate {
        "image/png" => Some("image/png"),
        "image/jpeg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

async fn background(State(state): State<Appearance>) -> Response {
    match state.storage.get_bounded(BACKGROUND, MAX_BYTES).await {
        Ok((body, content_type)) => match media_type(&content_type) {
            Some(media) => no_store(([(header::CONTENT_TYPE, media)], body).into_response()),
            None => error(
                StatusCode::SERVICE_UNAVAILABLE,
                "appearance_image_unavailable",
            ),
        },
        Err(ArtifactError::ObjectMissing) => {
            error(StatusCode::NOT_FOUND, "appearance_image_missing")
        }
        Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "appearance_image_unavailable",
        ),
    }
}

async fn upload(State(state): State<Appearance>, request: Request) -> Response {
    if !state.admin.csrf(request.headers(), request.uri()) {
        return admin::error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(response) = require_admin(&state.admin, request.headers()) {
        return response;
    }
    let declared = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|raw| raw.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let Ok(body) = to_bytes(request.into_body(), MAX_BYTES).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "appearance_image_size");
    };
    let validated = tokio::task::spawn_blocking(move || {
        let media = validate(&body, &declared)?;
        Ok((body, media))
    })
    .await;
    let (body, media) = match validated {
        Ok(Ok(result)) => result,
        Ok(Err(code)) => return error(StatusCode::UNPROCESSABLE_ENTITY, code),
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "appearance_upload_unavailable",
            );
        }
    };
    match state
        .storage
        .put_object(BACKGROUND, media, body.into())
        .await
    {
        Ok(()) => reply(StatusCode::OK, json!({"media_type":media})),
        Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "appearance_upload_unavailable",
        ),
    }
}

fn validate(body: &[u8], declared: &str) -> Result<&'static str, &'static str> {
    const INVALID: &str = "appearance_image_invalid";
    if body.is_empty() || body.len() > MAX_BYTES {
        return Err("appearance_image_size");
    }
    let declared = media_type(declared).ok_or("appearance_image_type")?;
    let reader = ImageReader::new(Cursor::new(body))
        .with_guessed_format()
        .map_err(|_| INVALID)?;
    let actual = match reader.format() {
        Some(ImageFormat::Png) => {
            let mut options = png::DecodeOptions::default();
            options.set_skip_ancillary_crc_failures(false);
            let mut reader = png::Decoder::new_with_options(Cursor::new(body), options);
            let header = reader.read_header_info().map_err(|_| INVALID)?;
            dimensions(header.width, header.height)?;
            reader
                .read_info()
                .map_err(|_| INVALID)?
                .finish()
                .map_err(|_| INVALID)?;
            "image/png"
        }
        Some(format @ (ImageFormat::Jpeg | ImageFormat::WebP)) => {
            let image = reader.into_decoder().map_err(|_| INVALID)?;
            let (width, height) = image.dimensions();
            dimensions(width, height)?;
            if format == ImageFormat::Jpeg {
                "image/jpeg"
            } else {
                "image/webp"
            }
        }
        Some(_) => return Err("appearance_image_type"),
        None => return Err(INVALID),
    };
    if actual != declared {
        return Err("appearance_image_type");
    }
    Ok(declared)
}

fn dimensions(width: u32, height: u32) -> Result<(), &'static str> {
    if width < 128 || height < 128 || u64::from(width) * u64::from(height) > 40_000_000 {
        return Err("appearance_image_dimensions");
    }
    Ok(())
}
