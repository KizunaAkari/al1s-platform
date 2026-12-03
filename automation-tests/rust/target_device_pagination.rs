use super::*;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use tower::ServiceExt;

#[test]
fn both_queries_preserve_the_page_size_and_cursor() {
    let cursor = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    for (limit, expected) in [
        ("", 50),
        ("&limit=1", 1),
        ("&limit=24", 24),
        ("&limit=50", 50),
        ("&limit=100", 100),
    ] {
        let list_uri = format!("/?after_id={cursor}{limit}").parse().unwrap();
        let Query(page) = Query::<Page>::try_from_uri(&list_uri).unwrap();
        assert_eq!((page.after_id, page.limit), (Some(cursor), expected));

        let discovery_uri = format!("/?terminal_id={terminal}&after_id={cursor}{limit}")
            .parse()
            .unwrap();
        let Query(page) = Query::<Discoveries>::try_from_uri(&discovery_uri).unwrap();
        assert_eq!(
            (page.terminal_id, page.after_id, page.limit),
            (terminal, Some(cursor), expected)
        );
    }
}

#[tokio::test]
async fn invalid_limits_keep_the_http_error_on_both_routes() {
    let admin = Arc::new(AdminSessions::new("fixture-password", false, vec![]));
    let pool = PgPool::connect_lazy("postgresql://fixture@127.0.0.1:1/fixture").unwrap();
    pool.close().await;
    let app = target_device_routes(pool, admin.clone())
        .merge(admin::router(admin))
        .layer(Extension(RequestId("fixture".parse().unwrap())));
    let login = Request::post("/api/v1/auth/login")
        .header("x-al1s-csrf", "1")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"password":"fixture-password"}"#))
        .unwrap();
    let response = app.clone().oneshot(login).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();

    for base in [
        "/api/v1/target-devices?".to_owned(),
        format!(
            "/api/v1/target-devices/adb-discoveries?terminal_id={}&",
            Uuid::new_v4()
        ),
    ] {
        for limit in ["0", "101", "256", "invalid", "1&limit=2"] {
            let request = Request::get(format!("{base}limit={limit}"))
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{base}limit={limit}"
            );
            let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                json!({"detail":"Invalid target device request"})
            );
        }
    }
}
