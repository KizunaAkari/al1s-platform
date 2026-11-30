use axum::http::{Method, Request};
use tower::ServiceExt;

use super::*;

#[test]
fn attachment_names_keep_unicode_and_reject_header_control_characters() {
    assert_eq!(encoded_name("截图\r\n/1.png"), "%E6%88%AA%E5%9B%BE___1.png");
    assert_eq!(encoded_name("~ 0_.mp4"), "~%200_.mp4");
    assert_eq!(encoded_name(&"x".repeat(201)).len(), 200);
}

#[tokio::test]
async fn task_media_routes_require_admin_and_csrf_before_reading_postgres() {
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
    let app = task_media_routes(
        pool,
        storage,
        Arc::new(AdminSessions::new("fixture", false, vec![])),
    )
    .layer(Extension(RequestId("fixture".parse().unwrap())));
    let id = Uuid::new_v4();
    let task = format!("/api/v1/tasks/{id}");
    let attempt = format!("{task}/attempts/{id}");
    for (method, path, csrf, status) in [
        (
            Method::GET,
            format!("{task}/details?execution_id={id}"),
            false,
            401,
        ),
        (Method::HEAD, format!("{task}/recordings/{id}"), false, 401),
        (
            Method::GET,
            format!("{task}/recordings/{id}/download"),
            false,
            401,
        ),
        (
            Method::GET,
            format!("{attempt}/screenshots/{id}?preview=true"),
            false,
            401,
        ),
        (
            Method::POST,
            format!("{attempt}/confirm-failure"),
            false,
            403,
        ),
        (
            Method::POST,
            format!("{attempt}/confirm-failure"),
            true,
            401,
        ),
    ] {
        let mut request = Request::builder().method(method).uri(path);
        if csrf {
            request = request.header("x-al1s-csrf", "1");
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
}

#[tokio::test]
async fn unknown_length_body_is_drained_to_its_completion_action() {
    use futures_util::stream;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let receipts = Arc::new(AtomicUsize::new(0));
    let sent = receipts.clone();
    let app = Router::new().route(
        "/screenshot",
        get(move || {
            let sent = sent.clone();
            async move {
                Body::from_stream(stream::try_unfold((0, sent), |(part, sent)| async move {
                    if part == 0 {
                        return Ok(Some((vec![1u8, 2, 3], (1, sent))));
                    }
                    sent.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, std::io::Error>(None)
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reply = reqwest::Client::new()
        .get(format!("http://{addr}/screenshot"))
        .send()
        .await
        .unwrap();
    assert!(!reply.headers().contains_key(header::CONTENT_LENGTH));
    assert_eq!(reply.bytes().await.unwrap().as_ref(), &[1u8, 2, 3]);
    assert_eq!(receipts.load(Ordering::SeqCst), 1);
    server.abort();
}
