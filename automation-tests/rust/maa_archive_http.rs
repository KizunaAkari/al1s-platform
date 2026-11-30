use std::time::Duration;

use axum::{
    body::Body,
    http::{Method, Request},
};
use tower::ServiceExt;

use super::*;

#[tokio::test]
async fn archives_require_admin_and_use_download_headers_and_the_shared_limit() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:1/fixture")
        .unwrap();
    let storage = Storage::new(
        "http://127.0.0.1:1",
        "fixture".into(),
        "fixture".into(),
        "fixture".into(),
        Duration::from_secs(1),
    )
    .unwrap();
    let admin = Arc::new(AdminSessions::new("fixture", false, vec![]));
    let request_id = RequestId("fixture".parse().unwrap());
    let router = maa_archive_routes(
        pool.clone(),
        storage.clone(),
        admin.clone(),
        TaskTracker::new(),
        CancellationToken::new(),
    )
    .layer(Extension(request_id.clone()));
    let id = Uuid::new_v4();
    for path in [
        format!("/api/v1/maa/strategies/{id}/archive"),
        format!("/api/v1/maa/scripts/{id}/versions/{id}/archive"),
        format!("/api/v1/maa/imports/{id}"),
        format!("/api/v1/maa/imports/{id}/operation"),
        format!("/api/v1/maa/imports/{id}/items"),
    ] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/maa/imports/{id}/cancel"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"row_version":1}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let reply = archive_response(vec![1, 2, 3], "maa-fixture.zip");
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.headers()[header::CONTENT_TYPE], "application/zip");
    assert_eq!(
        reply.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"maa-fixture.zip\""
    );
    assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(reply.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let context = Context {
        pool,
        storage,
        admin,
        export_slot: Arc::new(Semaphore::new(1)),
        upload_slot: Arc::new(Semaphore::new(1)),
        tasks: TaskTracker::new(),
        shutdown: CancellationToken::new(),
    };
    let _permit = context.export_slot.try_acquire().unwrap();
    assert_eq!(
        archive_reply(
            &context,
            &request_id,
            Selection::Strategy(id),
            "ignored.zip".into()
        )
        .await
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}
