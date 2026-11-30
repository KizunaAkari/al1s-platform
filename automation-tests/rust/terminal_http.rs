use axum::body::{Body, to_bytes};
use axum::http::{Method, Request};
use tower::ServiceExt;

use super::*;

#[tokio::test]
async fn management_and_device_routes_keep_their_authentication_boundaries() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(1))
        .connect_lazy("postgresql://fixture@127.0.0.1:1/fixture")
        .unwrap();
    let app = terminal_routes(pool, Arc::new(AdminSessions::new("fixture", false, vec![])))
        .layer(Extension(RequestId("fixture".parse().unwrap())));
    let terminal = Uuid::new_v4();
    let heartbeat = json!({"expected_version":1,"service_status":"online",
        "acceptance_status":"accepting","agent_version":"fixture"});
    let path = format!("/api/v1/terminals/{terminal}");
    for (method, route, code, marker, body, csrf) in [
        (
            Method::GET,
            "/api/v1/terminal/identity".to_owned(),
            401,
            "invalid_terminal_credential",
            None,
            false,
        ),
        (
            Method::GET,
            "/api/v1/terminals".to_owned(),
            401,
            "admin_login_required",
            None,
            false,
        ),
        (
            Method::POST,
            "/api/v1/terminals/registration-grants".to_owned(),
            403,
            "admin_csrf_rejected",
            Some(json!({})),
            false,
        ),
        (
            Method::POST,
            "/api/v1/terminals/registration-grants".to_owned(),
            401,
            "admin_login_required",
            Some(json!({})),
            true,
        ),
        (
            Method::GET,
            format!("{path}/capability-profile"),
            401,
            "admin_login_required",
            None,
            false,
        ),
        (
            Method::POST,
            format!("{path}/heartbeat"),
            401,
            "invalid_terminal_credential",
            Some(heartbeat),
            false,
        ),
        (
            Method::DELETE,
            path,
            401,
            "admin_login_required",
            Some(json!({"expected_version":1})),
            true,
        ),
        (
            Method::POST,
            "/api/v1/terminals/register".to_owned(),
            400,
            "invalid_registration_code",
            Some(
                json!({"installation_id":terminal,"terminal_type":"android","display_name":"test",
                     "agent_version":"fixture","registration_code":"malformed-fixture-token"}),
            ),
            false,
        ),
    ] {
        let credential = if route.ends_with("/heartbeat") {
            format!("Bearer {}.not-the-owner", Uuid::new_v4())
        } else {
            "Bearer malformed-fixture-token".to_owned()
        };
        let mut request = Request::builder()
            .method(method)
            .uri(route)
            .header("content-type", "application/json")
            .header("authorization", credential);
        if csrf {
            request = request.header("x-al1s-csrf", "1");
        }
        let response = app
            .clone()
            .oneshot(
                request
                    .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), code);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["code"], marker);
    }
}
