use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, Request as HttpRequest},
};
use serde_json::Value;
use tower::ServiceExt;

use super::*;

const TOKEN: &str = "isolated-ops-contract-token-value-only";

fn app(ops: Option<Ops>) -> Router {
    let admin = Arc::new(AdminSessions::new(
        "bot-control-fixture-password",
        false,
        vec![],
    ));
    bot_control_routes(admin.clone(), ops).merge(super::super::operations_routes(
        admin,
        std::path::PathBuf::new(),
    ))
}

async fn login(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            HttpRequest::post("/api/v1/auth/login")
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"password":"bot-control-fixture-password"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

async fn call(app: &Router, request: HttpRequest<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn bot_control_rejects_missing_configuration_and_browser_authority() {
    for url in [
        "",
        "http://user@ops.example.test",
        "http://ops.example.test/path",
        "http://ops.example.test?x=1",
        "http://ops.example.test#x",
        "file:///etc/ops",
        "http://ops.example.test\\private",
    ] {
        assert!(Ops::new(url, TOKEN).is_none());
    }
    assert!(Ops::new("http://ops.example.test", "short").is_none());
    let app = app(None);
    let path = "/api/v1/bots/containers/qq";
    let (status, body) = call(&app, HttpRequest::get(path).body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "admin_login_required");
    let cookie = login(&app).await;
    let (status, body) = call(
        &app,
        HttpRequest::get(path)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, json!({"code":"bot_control_not_configured"}));
    let (status, body) = call(
        &app,
        HttpRequest::post(path)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"action":"start","revision":"a".repeat(64)}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "admin_csrf_rejected");
}

#[derive(Default)]
struct Mock {
    seen: Mutex<Vec<(Method, String, Option<String>, Option<String>, Value)>>,
    redirected: AtomicUsize,
}

async fn ops(State(state): State<Arc<Mock>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_owned();
    if path == "/foreign" {
        state.redirected.fetch_add(1, Ordering::SeqCst);
        return StatusCode::OK.into_response();
    }
    assert_eq!(
        parts.headers[header::AUTHORIZATION],
        format!("Bearer {TOKEN}")
    );
    assert!(!parts.headers.contains_key(header::COOKIE));
    assert_eq!(parts.headers[header::CONTENT_TYPE], "application/json");
    let revision = parts
        .headers
        .get(header::IF_MATCH)
        .map(|value| value.to_str().unwrap().to_owned());
    let key = parts
        .headers
        .get("idempotency-key")
        .map(|value| value.to_str().unwrap().to_owned());
    let body = to_bytes(body, 32 * 1024).await.unwrap();
    let value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    state
        .seen
        .lock()
        .unwrap()
        .push((parts.method.clone(), path.clone(), revision, key, value));
    match (parts.method,path.as_str()) {
        (Method::GET,"/containers/qq")=>Json(json!({"alias":"qq","instance_id":"instance-fixture","running":true,
            "status":"running","started_at":"","finished_at":"","health":"healthy","revision":"a".repeat(64),"ops_only":"hidden"})).into_response(),
        (Method::POST,"/containers/qq")=>(StatusCode::CONFLICT,Json(json!({"detail":"ops-only private data"}))).into_response(),
        (Method::GET,"/containers/discord")=>axum::response::Redirect::temporary("/foreign").into_response(),
        (Method::GET,"/qq/device-identity")=>Json(json!({"mode":"direct","available":true,"revision":"b".repeat(64),
            "configured":false,"desired":{"device_name":" fixture ","guid":"11111111111111111111111111111111"},
            "current_guid":"11111111111111111111111111111111","applied":null,"pending":false,"phase":"uninitialized",
            "error_code":null,"observed_at":"2026-11-30T00:00:00Z"})).into_response(),
        (Method::PUT,"/qq/device-identity")=>(StatusCode::CONFLICT,Json(json!({"code":"qq_device_settings_direct_only","detail":"hidden"}))).into_response(),
        _=>StatusCode::NOT_FOUND.into_response(),
    }
}

#[tokio::test]
async fn bot_ops_proxy_preserves_admin_contract_without_redirect_or_retry() {
    let state = Arc::new(Mock::default());
    let fake = Router::new().fallback(ops).with_state(state.clone());
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let upstream = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, fake).await.unwrap() });
    let app = app(Ops::new(&upstream, TOKEN));
    let cookie = login(&app).await;
    let read = |path| {
        HttpRequest::get(path)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap()
    };
    let (status, state_read) = call(&app, read("/api/v1/bots/containers/qq")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(state_read["running"], true);
    assert!(state_read.get("ops_only").is_none());
    let (status, body) = call(&app, read("/api/v1/bots/containers/discord")).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body, json!({"code":"control_rejected"}));
    assert_eq!(state.redirected.load(Ordering::SeqCst), 0);
    let restart = json!({"action":"restart","revision":"a".repeat(64)});
    let (status, body) = call(
        &app,
        HttpRequest::post("/api/v1/bots/containers/qq")
            .header(header::COOKIE, &cookie)
            .header("x-al1s-csrf", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(restart.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body, json!({"code":"control_conflict_refresh_required"}));
    let (status, body) = call(&app, read("/api/v1/bots/qq/device-identity")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["desired"]["device_name"], "fixture");
    let key = Uuid::new_v4();
    let revision = "b".repeat(64);
    let identity = json!({"settings":{"device_name":" 台式机 ","guid":"A1111111-2222-3333-4444-555555555555"},"confirm_guid_change":true});
    let put = |rev: &str| {
        HttpRequest::put("/api/v1/bots/qq/device-identity")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, &cookie)
            .header("x-al1s-csrf", "1")
            .header(header::IF_MATCH, rev)
            .header("Idempotency-Key", key.to_string())
            .body(Body::from(identity.to_string()))
            .unwrap()
    };
    assert_eq!(
        call(&app, put("invalid")).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (status, body) = call(&app, put(&format!("\"{revision}\""))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body, json!({"code":"qq_device_settings_direct_only"}));
    let seen = state.seen.lock().unwrap();
    assert_eq!(seen.len(), 5);
    assert_eq!(seen[2].4, restart);
    assert_eq!(
        seen[4],
        (
            Method::PUT,
            "/qq/device-identity".to_owned(),
            Some(revision),
            Some(key.to_string()),
            json!({"settings":{"device_name":"台式机","guid":"a1111111222233334444555555555555"},"confirm_guid_change":true})
        )
    );
    server.abort();
}
