use axum::body::Body;
use axum::http::{Method, Request};
use tower::ServiceExt;

use super::*;

#[tokio::test]
async fn task_schedule_and_execution_routes_require_operator_context() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:1/fixture")
        .unwrap();
    let router = work_routes(pool, Arc::new(AdminSessions::new("fixture", false, vec![])))
        .layer(Extension(RequestId("fixture".parse().unwrap())));
    let id = Uuid::new_v4();
    for (method, path, csrf, status) in [
        (Method::GET, "/api/v1/tasks?limit=5".to_owned(), false, 401),
        (
            Method::GET,
            format!("/api/v1/task-schedules/{id}/occurrences?scope=history"),
            false,
            401,
        ),
        (Method::GET, format!("/api/v1/executions/{id}"), false, 401),
        (Method::POST, "/api/v1/tasks".to_owned(), false, 403),
        (
            Method::POST,
            format!("/api/v1/task-schedules/{id}/revision"),
            true,
            401,
        ),
        (
            Method::POST,
            format!("/api/v1/executions/{id}/redeliver-blocked-package"),
            false,
            403,
        ),
        (
            Method::POST,
            format!("/api/v1/executions/{id}/retry-original-snapshot"),
            true,
            401,
        ),
        (Method::DELETE, format!("/api/v1/tasks/{id}"), true, 401),
    ] {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if csrf {
            request = request.header("x-al1s-csrf", "1");
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::from("{}")).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
}

#[test]
fn frontend_schedule_query_parameters_deserialize_with_their_cursor() {
    let uri: Uri = "/api/v1/task-schedules?limit=20&sort=desc&cursor=fixture"
        .parse()
        .unwrap();
    let Query(q) = Query::<SchedulePage>::try_from_uri(&uri).unwrap();
    assert_eq!(q.limit, 20);
    assert_eq!(q.cursor.as_deref(), Some("fixture"));
    assert!(matches!(q.sort, Sort::Desc));
    let uri: Uri = "/api/v1/task-schedules/one/occurrences?limit=3&scope=history"
        .parse()
        .unwrap();
    let Query(q) = Query::<OccurrencePage>::try_from_uri(&uri).unwrap();
    assert_eq!(q.limit, 3);
    assert!(matches!(q.scope, Scope::History));
}
