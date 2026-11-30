use std::path::{Path, PathBuf};

use axum::Router;
use axum::extract::State;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};

#[derive(Clone)]
struct Frontend {
    assets: ServeDir,
    index: ServeFile,
}

pub fn serve_frontend(router: Router, directory: PathBuf) -> Result<Router, &'static str> {
    let index = directory.join("index.html");
    if !index.is_file() {
        return Err("configured frontend has no index.html");
    }
    Ok(router.fallback_service(any(asset).with_state(Frontend {
        assets: ServeDir::new(directory),
        index: ServeFile::new(index),
    })))
}

async fn asset(State(frontend): State<Frontend>, request: axum::extract::Request) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().trim_start_matches('/').to_owned();
    if path == "api" || path.starts_with("api/") {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"detail":"Not Found"})),
        )
            .into_response();
    }
    let fallback = matches!(method, Method::GET | Method::HEAD)
        && !path.starts_with("assets/")
        && Path::new(&path).extension().is_none()
        && !path.to_ascii_lowercase().contains("%2e")
        && !path.contains('\\');
    let index_request = fallback.then(|| {
        let mut index = axum::extract::Request::new(axum::body::Body::empty());
        *index.method_mut() = method;
        *index.headers_mut() = request.headers().clone();
        index
    });
    let response = match frontend.assets.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    if response.status() == StatusCode::NOT_FOUND {
        if let Some(index_request) = index_request {
            let index = match frontend.index.oneshot(index_request).await {
                Ok(index) => index,
                Err(never) => match never {},
            };
            return super::no_store(index.into_response());
        }
    }
    let html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|media| media.as_bytes().starts_with(b"text/html"));
    if html || path.is_empty() || path.ends_with(".html") {
        super::no_store(response.into_response())
    } else {
        response.into_response()
    }
}
