use axum::{
    body::Body,
    http::{Method, Request},
};
use tower::ServiceExt;

use super::*;

#[tokio::test]
async fn quick_test_operator_and_terminal_routes_use_their_own_authentication() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:1/fixture")
        .unwrap();
    let storage = Storage::new(
        "http://127.0.0.1:1",
        "fixtures".into(),
        "local".into(),
        "local".into(),
        std::time::Duration::from_millis(10),
    )
    .unwrap();
    let app = quick_test_routes(
        pool,
        storage,
        Arc::new(AdminSessions::new("fixture", false, vec![])),
    )
    .layer(Extension(RequestId("fixture".parse().unwrap())));
    let id = Uuid::new_v4();
    let script = format!("/api/v1/maa/scripts/{id}");
    for (method, path, csrf, status) in [
        (Method::POST, format!("{script}/static-check"), false, 403),
        (
            Method::POST,
            format!("{script}/quick-test-definition"),
            true,
            401,
        ),
        (
            Method::GET,
            format!("{script}/quick-tests/{id}/screenshots"),
            false,
            401,
        ),
        (
            Method::GET,
            "/api/v1/terminal/quick-tests?limit=20".to_owned(),
            false,
            401,
        ),
        (
            Method::POST,
            format!("/api/v1/terminal/quick-tests/{id}/claim"),
            false,
            401,
        ),
        (
            Method::GET,
            format!("/api/v1/terminal/quick-tests/{id}/control"),
            false,
            401,
        ),
    ] {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if csrf {
            request = request.header("x-al1s-csrf", "1");
        }
        let reply = app
            .clone()
            .oneshot(request.body(Body::from("{}")).unwrap())
            .await
            .unwrap();
        assert_eq!(reply.status(), status);
    }
}
