use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::{delete, get, put};
use axum::{Extension, Router};
use chrono::TimeDelta;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;

use crate::http::{RequestId, artifact_routes};
use crate::storage::{ArtifactError, Storage};

#[tokio::test]
async fn s3_upload_signs_public_origin_and_only_publishes_verified_bytes() {
    const MEDIA: &str = "image/png";
    const DATA: &[u8] = b"exact staged artifact content";
    type Received = Arc<Mutex<Vec<Bytes>>>;
    let received: Received = Arc::default();
    let router = Router::new()
        .route(
            "/test-bucket/staging",
            get(|| async { ([(header::CONTENT_TYPE, MEDIA)], DATA) }),
        )
        .route(
            "/test-bucket/verified",
            put(
                |State(received): State<Received>, headers: HeaderMap, body: Bytes| async move {
                    assert_eq!(headers[header::CONTENT_TYPE], MEDIA);
                    received.lock().unwrap().push(body);
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/test-bucket/retry-delete",
            delete(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        )
        .with_state(received.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
    let storage = Storage::new(
        &endpoint,
        "test-bucket".to_owned(),
        "fixture".to_owned(),
        "fixture-only-key".to_owned(),
        Duration::from_secs(3),
    )
    .unwrap()
    .with_public_endpoint("https://EXAMPLE.invalid:8443")
    .unwrap();
    let sha = format!("{:x}", Sha256::digest(DATA));
    let sign = storage
        .presign_upload(
            "artifacts/terminal id/file",
            MEDIA,
            &sha,
            TimeDelta::minutes(15),
        )
        .await
        .unwrap();
    let wire = serde_json::to_value(sign).unwrap();
    assert_eq!(wire["method"], "PUT");
    assert_eq!(
        wire["headers"],
        json!({"Content-Type":MEDIA, "x-amz-meta-sha256":sha})
    );
    let url = url::Url::parse(wire["url"].as_str().unwrap()).unwrap();
    assert_eq!(url.host_str(), Some("example.invalid"));
    assert_eq!(url.port(), Some(8443));
    assert_eq!(url.path(), "/test-bucket/artifacts/terminal%20id/file");
    let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query["X-Amz-Expires"], "900");
    assert_eq!(
        query["X-Amz-SignedHeaders"],
        "content-type;host;x-amz-meta-sha256"
    );
    assert_eq!(query["X-Amz-Signature"].len(), 64);

    let size = DATA.len() as i64;
    assert_eq!(
        storage
            .finalize_artifact("staging", "verified", size, &"0".repeat(64), MEDIA)
            .await,
        Err(ArtifactError::Mismatch("Uploaded object digest mismatch"))
    );
    assert_eq!(
        storage
            .finalize_artifact("staging", "verified", size + 1, &sha, MEDIA)
            .await,
        Err(ArtifactError::Mismatch("Uploaded object metadata mismatch"))
    );
    assert_eq!(
        storage
            .finalize_artifact("missing", "verified", size, &sha, MEDIA)
            .await,
        Err(ArtifactError::ObjectMissing)
    );
    assert!(received.lock().unwrap().is_empty());
    storage
        .finalize_artifact("staging", "verified", size, &sha, MEDIA)
        .await
        .unwrap();
    assert_eq!(&*received.lock().unwrap(), &[Bytes::from_static(DATA)]);
    assert_eq!(storage.delete("retry-delete").await, Err("ClientError"));
    server.abort();
}

#[tokio::test]
async fn artifact_routes_reject_unauthorized_requests_before_storage_or_database_io() {
    let db = PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:9/component_test")
        .unwrap();
    let s3 = Storage::new(
        "http://127.0.0.1:9",
        "test-bucket".to_owned(),
        "fixture".to_owned(),
        "fixture-only-key".to_owned(),
        Duration::from_secs(1),
    )
    .unwrap();
    let (router, _completion) = artifact_routes(db, s3);
    let router = router.layer(Extension(RequestId("fixture".parse().unwrap())));
    let base = "/api/v1/terminal/artifacts/uploads";
    let id = Uuid::from_u128(1);
    let body = json!({
        "owner_kind":"formal_attempt", "owner_id":id, "artifact_kind":"screenshot",
        "file_name":"result.png", "sha256":"0".repeat(64), "size_bytes":12, "media_type":"image/png",
    }).to_string();
    let create = Request::post(base)
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", "fixture")
        .body(Body::from(body))
        .unwrap();
    let read = Request::get(format!("{base}/{id}"))
        .body(Body::empty())
        .unwrap();
    let complete = Request::post(format!("{base}/{id}/complete"))
        .header("Prefer", "respond-async")
        .body(Body::empty())
        .unwrap();
    for request in [create, read, complete] {
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "invalid_terminal_credential");
    }
}
