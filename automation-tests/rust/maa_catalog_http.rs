use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use serde_json::Value;
use tower::ServiceExt;

use super::*;

#[tokio::test]
async fn catalog_reads_require_admin_and_writes_also_require_csrf() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:1/fixture")
        .unwrap();
    let app = maa_catalog_routes(pool, Arc::new(AdminSessions::new("fixture", false, vec![])))
        .layer(Extension(RequestId("fixture".parse().unwrap())));
    let script = format!("/api/v1/maa/scripts/{}", Uuid::new_v4());
    let application = format!("/api/v1/maa/applications/{}", Uuid::new_v4());
    let strategy = format!("/api/v1/maa/strategies/{}", Uuid::new_v4());
    for (method, path, csrf, expected) in [
        (
            Method::GET,
            format!("{script}/versions?newest_first=true"),
            false,
            401,
        ),
        (Method::PATCH, script.clone(), false, 403),
        (Method::PUT, format!("{script}/document"), true, 401),
        (Method::DELETE, script, true, 401),
        (Method::GET, application.clone(), false, 401),
        (
            Method::GET,
            format!("{application}/delete-preview"),
            false,
            401,
        ),
        (Method::PATCH, application.clone(), true, 401),
        (Method::DELETE, application.clone(), false, 403),
        (Method::DELETE, format!("{application}/icon"), true, 401),
        (Method::PUT, format!("{application}/icon"), false, 403),
        (Method::POST, format!("{application}/devices"), false, 403),
        (
            Method::GET,
            format!("{strategy}/edit-definition"),
            false,
            401,
        ),
        (Method::PUT, format!("{strategy}/definition"), false, 403),
        (Method::DELETE, strategy, true, 401),
    ] {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        if csrf {
            request = request.header("x-al1s-csrf", "1");
        }
        let reply = app
            .clone()
            .oneshot(request.body(Body::from("{}")).unwrap())
            .await
            .unwrap();
        assert_eq!(reply.status(), expected);
    }
}

#[tokio::test]
async fn python_strategy_receipt_uses_created_and_saved_response_shapes() {
    let id = RequestId("fixture".parse().unwrap());
    let body = json!({"strategy":{"name":"existing","row_version":2,
        "created_at":"2026-01-02T03:04:05.120000+00:00","updated_at":"2026-01-02T03:04:06+00:00"},
        "published_version":{"revision":1,"created_at":"2026-01-02T03:04:05.120000+00:00"},
        "modules":[],"reused_version":false});
    for (status, output) in [(201, Output::StrategyCreated), (200, Output::StrategySaved)] {
        let result = mutation_reply(
            &id,
            Ok(Mutation {
                status,
                body: body.clone(),
                replayed: true,
                created_at: Utc::now(),
            }),
            output,
        );
        assert_eq!(result.status(), status as u16);
        assert_eq!(result.headers()[header::ETAG], "\"2\"");
        assert_eq!(result.headers()["idempotency-replayed"], "true");
        let bytes = to_bytes(result.into_body(), 4096).await.unwrap();
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        if status == 201 {
            assert_eq!(
                response["strategy"]["created_at"],
                "2026-01-02T03:04:05.120000Z"
            );
            assert_eq!(
                response["published_version"]["created_at"],
                "2026-01-02T03:04:05.120000Z"
            );
            assert!(response["modules"].is_array());
        } else {
            assert_eq!(response["name"], "existing");
            assert!(response.get("published_version").is_none());
        }
    }
}

#[tokio::test]
async fn python_document_receipt_replays_with_numeric_etag_and_original_document() {
    assert_eq!(if_match("  \"123\"  ").unwrap(), 123);
    assert_eq!(if_match("123").unwrap(), 123);
    for invalid in ["W/\"1\"", "0", "", "\"\"", "1,2", "\" 1 \""] {
        assert!(if_match(invalid).is_err(), "{invalid}");
    }
    let id = RequestId("fixture".parse().unwrap());
    let script = json!({"name":"existing script","row_version":2,
        "created_at":"2026-01-02T03:04:05.123000+00:00", "updated_at":"2026-01-02T03:04:06+00:00"});
    let reply = mutation_reply(
        &id,
        Ok(Mutation {
            status: 200,
            body: json!({"script":script}),
            replayed: true,
            created_at: Utc::now(),
        }),
        Output::Document,
    );
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.headers()[header::ETAG], "\"2\"");
    assert_eq!(reply.headers()["idempotency-replayed"], "true");
    let body = to_bytes(reply.into_body(), 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body,
        json!({"name":"existing script","row_version":2,
        "created_at":"2026-01-02T03:04:05.123000Z", "updated_at":"2026-01-02T03:04:06Z"})
    );

    let application = mutation_reply(
        &id,
        Ok(Mutation {
            status: 200,
            body: json!({"display_name":"renamed","row_version":4,
        "created_at":"2026-01-02T03:04:05+00:00", "updated_at":"2026-01-02T03:04:06+00:00"}),
            replayed: true,
            created_at: Utc::now(),
        }),
        Output::Application,
    );
    assert_eq!(application.headers()[header::ETAG], "\"4\"");
    assert_eq!(application.headers()["idempotency-replayed"], "true");
    let body = to_bytes(application.into_body(), 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body.get("icon_data_url"), Some(&Value::Null));
    assert_eq!(body["updated_at"], "2026-01-02T03:04:06Z");

    let reordered = mutation_reply(
        &id,
        Ok(Mutation {
            status: 204,
            body: json!({}),
            replayed: false,
            created_at: Utc::now(),
        }),
        Output::Plain,
    );
    assert_eq!(reordered.status(), 204);
    assert!(!reordered.headers().contains_key(header::ETAG));
    assert_eq!(reordered.headers()["idempotency-replayed"], "false");
    assert!(
        to_bytes(reordered.into_body(), 1024)
            .await
            .unwrap()
            .is_empty()
    );
}
