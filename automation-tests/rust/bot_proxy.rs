use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Json,
    body::to_bytes,
    extract::Path,
    http::{HeaderMap, HeaderValue, Request as HttpRequest},
    routing::get,
};
use serde_json::Value;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;

use super::*;
use crate::bot_proxy::Destination;
use crate::http::operations_routes;

const TOKEN: &str = "isolated-reference-meme-control-token-only";
const PASSWORD: &str = "local-bot-proxy-fixture-password";
const ID: &str = "2adf3140-c9b2-4542-8ec6-e3d417977db0";

fn plan(group: &str, path: &str, method: &str) -> RequestPlan {
    admin_plan(group, path, method, None).unwrap()
}

#[test]
fn drawing_image_preview_limit_is_separate_from_other_routes() {
    assert_eq!(plan("ai", &format!("drawing/{ID}/presets/{ID}/preview"), "POST").limit, 17 * 1024 * 1024);
    assert_eq!(plan("ai", &format!("drawing/{ID}/presets/{ID}/check"), "POST").limit, 9 * 1024 * 1024);
    assert_eq!(plan("ai", &format!("image-search/{ID}/test/lens"), "POST").limit, 8 * 1024 * 1024);
}

#[test]
fn compatibility_table_keeps_route_specific_limits_and_timeouts() {
    for engine in [
        "lens", "saucenao", "tracemoe", "iqdb", "baidu", "bing", "yandex", "google",
    ] {
        let path = format!("image-search/{ID}/test/{engine}");
        let request = plan("ai", &path, "POST");
        assert_eq!(request.path, format!("/api/v1/bots/ai/{path}"));
        assert_eq!(request.timeout, 180);
        assert_eq!(request.limit, 8 * 1024 * 1024);
    }
    for (scope, endpoint, method, limit, timeout) in [
        ("quant", format!("settings/{ID}"), "PUT", 65536, 15),
        ("quant", "credentials/tushare".into(), "PUT", 4096, 15),
        ("freqtrade", "status".into(), "GET", 0, 15),
        (
            "trading",
            format!("{ID}/futures/actions"),
            "POST",
            4096,
            160,
        ),
        ("trading", format!("{ID}/spot/orders"), "GET", 0, 130),
        (
            "trading",
            format!("commands/{ID}/quant/snapshot/preview"),
            "POST",
            65536,
            15,
        ),
        ("ai", format!("providers/test/{ID}"), "POST", 4096, 65),
        ("ai", format!("chat-profiles/{ID}/{ID}/test"), "POST", 0, 65),
        (
            "ai",
            format!("stickers/{ID}/import/123/4"),
            "POST",
            32 * 1024 * 1024,
            15,
        ),
        (
            "ai",
            format!("drawing/{ID}/presets/{ID}/check"),
            "POST",
            9 * 1024 * 1024,
            120,
        ),
        (
            "ai",
            format!("drawing/{ID}/presets/{ID}/preview"),
            "POST",
            17 * 1024 * 1024,
            15,
        ),
        (
            "ai",
            format!("drawing/{ID}/resources/warmup"),
            "POST",
            4096,
            120,
        ),
        ("ai", format!("drawing/{ID}/tasks"), "GET", 0, 15),
        ("ai", format!("drawing/{ID}/presets/{ID}"), "DELETE", 0, 15),
    ] {
        let selected = plan(scope, &endpoint, method);
        assert_eq!(
            (selected.limit, selected.timeout),
            (limit, timeout),
            "{endpoint}"
        );
        assert!(matches!(selected.destination, Destination::Qq));
    }
    let query = admin_plan(
        "ai",
        &format!("drawing/{ID}/tasks"),
        "GET",
        Some("view=sent&limit=1&limit=2"),
    )
    .unwrap();
    assert_eq!(query.query.as_deref(), Some("view=sent&limit=1&limit=2"));
    assert!(matches!(
        admin_plan(
            "ai",
            &format!("drawing/{ID}/settings"),
            "GET",
            Some("view=sent")
        ),
        Err(RouteError(StatusCode::BAD_REQUEST, "invalid_drawing_query"))
    ));
    assert!(matches!(
        admin_plan(
            "ai",
            &format!("image-search/{ID}/ai-model/test"),
            "POST",
            None
        ),
        Err(RouteError(StatusCode::NOT_FOUND, _))
    ));
    assert!(matches!(
        plan("memes", "discord/templates", "GET").destination,
        Destination::Discord
    ));
    assert!(matches!(
        plan("memes", "templates", "GET").destination,
        Destination::Default
    ));
    assert!(matches!(
        worker_plan("not-catalog", "GET"),
        Err(RouteError(StatusCode::NOT_FOUND, _))
    ));
    assert!(!matches!(worker_plan("catalog", "PUT"), Ok(_)));
}

fn app(proxy: BotProxy, pool: PgPool) -> Router {
    let admin = Arc::new(AdminSessions::new(PASSWORD, false, vec![]));
    bot_proxy_routes(admin.clone(), pool, proxy)
        .merge(operations_routes(admin, std::path::PathBuf::new()))
        .layer(Extension(RequestId(HeaderValue::from_static(
            "bot-proxy-fixture",
        ))))
}

fn fake_pool() -> PgPool {
    PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:1/al1s_execution_test")
        .unwrap()
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: impl Into<axum::body::Body>,
) -> Response {
    let mut req = HttpRequest::builder().method(method).uri(path);
    for (key, value) in headers {
        req = req.header(*key, *value);
    }
    app.clone()
        .oneshot(req.body(body.into()).unwrap())
        .await
        .unwrap()
}

async fn login(app: &Router) -> String {
    let response = call(
        app,
        Method::POST,
        "/api/v1/auth/login",
        &[("x-al1s-csrf", "1"), ("content-type", "application/json")],
        json!({"password":PASSWORD}).to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

async fn body(response: Response, status: StatusCode) -> Value {
    let actual = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let payload = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    assert_eq!(actual, status, "{}", String::from_utf8_lossy(&payload));
    serde_json::from_slice(&payload).unwrap()
}

async fn spawn(app: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (address, task)
}

#[tokio::test]
async fn drawing_image_proxy_allows_large_images_only_for_drawing_routes() {
    use axum::body::Bytes;
    use crate::bot_proxy::ProxyError;

    let (address, server) = spawn(Router::new().fallback(any(|request: Request| async move {
        let size = if request.uri().path().ends_with("/intermediate-image") {
            16 * 1024 * 1024 + 1
        } else {
            9 * 1024 * 1024
        };
        ([("x-al1s-meme-role", "qq")], vec![0u8; size])
    }))).await;
    let proxy = BotProxy::new("", &format!("http://{address}"), TOKEN).unwrap();
    let image = plan("ai", &format!("drawing/{ID}/tasks/{ID}/image"), "GET");
    let output = proxy.forward(image, Method::GET, Bytes::new(), &HeaderMap::new()).await.unwrap();
    assert_eq!(output.body.len(), 9 * 1024 * 1024);
    let oversized = plan("ai", &format!("drawing/{ID}/tasks/{ID}/intermediate-image"), "GET");
    assert!(matches!(proxy.forward(oversized, Method::GET, Bytes::new(), &HeaderMap::new()).await,
                     Err(ProxyError::InvalidResponse)));
    let generic = plan("ai", &format!("status/{ID}"), "GET");
    assert!(matches!(proxy.forward(generic, Method::GET, Bytes::new(), &HeaderMap::new()).await,
                     Err(ProxyError::InvalidResponse)));
    server.abort();
}

#[tokio::test]
async fn drawing_gateway_records_safe_upstream_failure() {
    use axum::body::Bytes;

    let (address, server) = spawn(Router::new().fallback(any(|| async move {
        (StatusCode::BAD_GATEWAY, [("x-al1s-meme-role", "qq")], "secret-response")
    }))).await;
    let (logs, mut received) = tokio::sync::mpsc::channel(4);
    let proxy = BotProxy::new("", &format!("http://{address}"), TOKEN).unwrap().with_logs(logs);
    let drawing = plan("ai", &format!("drawing/{ID}/tasks/{ID}"), "GET");
    let response = proxy.forward(drawing, Method::GET, Bytes::new(), &HeaderMap::new()).await.unwrap();
    assert_eq!(response.status, StatusCode::BAD_GATEWAY);
    assert_eq!(response.body, b"secret-response");
    let event = received.recv().await.unwrap();
    let diagnostic: Value = serde_json::from_str(&event.message).unwrap();
    assert_eq!(diagnostic["event"], "drawing_gateway_failed");
    assert_eq!(diagnostic["reason"], "upstream_http_status");
    assert_eq!(diagnostic["http_status"], 502);
    assert_eq!(diagnostic["task_id"], ID);
    assert!(!event.message.contains("secret-response"));
    assert!(!event.message.contains(TOKEN));

    let other = plan("ai", &format!("status/{ID}"), "GET");
    proxy.forward(other, Method::GET, Bytes::new(), &HeaderMap::new()).await.unwrap();
    assert!(received.try_recv().is_err());
    server.abort();
}

#[tokio::test]
async fn drawing_gateway_records_connection_failure() {
    use axum::body::Bytes;
    let (logs, mut received) = tokio::sync::mpsc::channel(2);
    let proxy = BotProxy::new("", "http://127.0.0.1:0", TOKEN).unwrap().with_logs(logs);
    let drawing = plan("ai", &format!("drawing/{ID}/tasks/{ID}"), "GET");
    assert!(proxy.forward(drawing, Method::GET, Bytes::new(), &HeaderMap::new()).await.is_err());
    let event = received.recv().await.unwrap();
    let diagnostic: Value = serde_json::from_str(&event.message).unwrap();
    assert_eq!(diagnostic["reason"], "connect_error");
    assert_eq!(diagnostic["task_id"], ID);
}

#[tokio::test]
async fn drawing_gateway_retires_idle_connections_before_backend_keepalive_expires() {
    use std::time::Duration;
    use axum::body::Bytes;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    let Ok(size) = socket.read(&mut chunk).await else { break };
                    if size == 0 { break; }
                    buffer.extend_from_slice(&chunk[..size]);
                    if buffer.windows(4).any(|part| part == b"\r\n\r\n") {
                        if socket.write_all(b"HTTP/1.1 200 OK\r\nx-al1s-meme-role: qq\r\ncontent-length: 2\r\n\r\n{}").await.is_err() { break; }
                        buffer.clear();
                    }
                }
            });
        }
    });
    let proxy = BotProxy::new("", &format!("http://{address}"), TOKEN).unwrap();
    let path = format!("drawing/{ID}/settings");
    proxy.forward(plan("ai", &path, "GET"), Method::GET, Bytes::new(), &HeaderMap::new()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(4200)).await;
    proxy.forward(plan("ai", &path, "GET"), Method::GET, Bytes::new(), &HeaderMap::new()).await.unwrap();
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn admin_proxy_sends_one_scoped_attempt_without_browser_credentials() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let (address, server) = spawn(Router::new().fallback(any(
        move |request: Request| async move {
            seen.fetch_add(1, Ordering::SeqCst);
            let (parts, payload) = request.into_parts();
            assert_eq!(parts.headers["x-al1s-meme-control"], TOKEN);
            assert!(!parts.headers.contains_key(header::COOKIE));
            assert!(!parts.headers.contains_key("x-al1s-csrf"));
            assert!(!parts.headers.contains_key(header::ORIGIN));
            if parts.uri.path().ends_with("/google") {
                return (
                    StatusCode::FOUND,
                    [
                        (header::LOCATION, "/unexpected"),
                        ("x-al1s-meme-role".parse().unwrap(), "qq"),
                    ],
                )
                    .into_response();
            }
            if parts.uri.path().ends_with("/bing") {
                return (StatusCode::OK, [("x-al1s-meme-role", "discord")], "{}").into_response();
            }
            if parts.uri.path().ends_with("/yandex") {
                return (
                    StatusCode::OK,
                    [("x-al1s-meme-role", "qq")],
                    vec![b'x'; 8 * 1024 * 1024 + 1],
                )
                    .into_response();
            }
            assert_eq!(
                parts.uri.path(),
                format!("/api/v1/bots/ai/image-search/{ID}/test/lens")
            );
            assert_eq!(parts.headers[header::CONTENT_TYPE], "image/png");
            assert_eq!(parts.headers[header::IF_MATCH], "5");
            assert_eq!(parts.headers["idempotency-key"], "fixture-replay-key");
            let data = to_bytes(payload, 1024).await.unwrap();
            assert_eq!(&data[..], b"synthetic image");
            (
                StatusCode::CONFLICT,
                [("x-al1s-meme-role", "qq"), ("set-cookie", "unsafe=fixture")],
                Json(json!({"detail":"image_search_busy"})),
            )
                .into_response()
        },
    )))
    .await;
    let url = format!("http://{address}");
    let app = app(BotProxy::new(&url, &url, TOKEN).unwrap(), fake_pool());
    let cookie = login(&app).await;
    let route = format!("/api/v1/bots/ai/image-search/{ID}/test/lens");
    assert_eq!(
        call(&app, Method::POST, &route, &[("cookie", &cookie)], "x")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&app, Method::POST, &route, &[("x-al1s-csrf", "1")], "x")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let headers = [
        ("cookie", cookie.as_str()),
        ("x-al1s-csrf", "1"),
        ("content-type", "image/png"),
        ("if-match", "5"),
        ("idempotency-key", "fixture-replay-key"),
    ];
    let response = call(&app, Method::POST, &route, &headers, "synthetic image").await;
    assert_eq!(
        response.headers()[header::X_CONTENT_TYPE_OPTIONS],
        "nosniff"
    );
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        body(response, StatusCode::CONFLICT).await["detail"],
        "image_search_busy"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let too_large = call(
        &app,
        Method::POST,
        &route,
        &headers,
        vec![b'x'; 8 * 1024 * 1024 + 1],
    )
    .await;
    assert_eq!(
        body(too_large, StatusCode::PAYLOAD_TOO_LARGE).await["detail"],
        "测试图片不能超过 8 MiB。"
    );
    for rejected in [
        route.replace("/lens", "/unknown"),
        format!("{route}?page=2"),
        format!("/api/v1/bots/ai/image-search/{ID}/supplement"),
    ] {
        let response = call(&app, Method::POST, &rejected, &headers, "x").await;
        assert!(response.status().is_client_error());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for engine in ["google", "bing", "yandex"] {
        let response = call(
            &app,
            Method::POST,
            &route.replace("/lens", &format!("/{engine}")),
            &headers,
            "x",
        )
        .await;
        assert_eq!(
            body(response, StatusCode::SERVICE_UNAVAILABLE).await["detail"],
            "表情包Bot后端响应无效"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    server.abort();
}

#[tokio::test]
async fn drawing_preset_delete_requires_admin_and_forwards_version_and_operation() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let (address, server) = spawn(Router::new().fallback(any(
        move |request: Request| async move {
            seen.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.method(), Method::DELETE);
            assert_eq!(
                request.uri().path(),
                format!("/api/v1/bots/ai/drawing/{ID}/presets/{ID}")
            );
            assert_eq!(request.headers()[header::IF_MATCH], "3");
            assert_eq!(request.headers()["idempotency-key"], "delete-fixture");
            assert_eq!(request.headers()["x-al1s-meme-control"], TOKEN);
            assert!(!request.headers().contains_key(header::COOKIE));
            ([("x-al1s-meme-role", "qq")], Json(json!({"deleted": true})))
        },
    )))
    .await;
    let url = format!("http://{address}");
    let app = app(BotProxy::new(&url, &url, TOKEN).unwrap(), fake_pool());
    let route = format!("/api/v1/bots/ai/drawing/{ID}/presets/{ID}");
    assert_eq!(
        call(&app, Method::DELETE, &route, &[("x-al1s-csrf", "1")], "")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let cookie = login(&app).await;
    assert_eq!(
        call(&app, Method::DELETE, &route, &[("cookie", &cookie)], "")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let headers = [
        ("cookie", cookie.as_str()),
        ("x-al1s-csrf", "1"),
        ("if-match", "3"),
        ("idempotency-key", "delete-fixture"),
    ];
    assert_eq!(
        body(
            call(&app, Method::DELETE, &route, &headers, "").await,
            StatusCode::OK
        )
        .await["deleted"],
        true
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn local_vision_is_admin_only_and_checks_the_fixed_nodes() {
    let (address, server) = spawn(
        Router::new()
            .route(
                "/system_stats",
                get(|| async { Json(json!({"system":{"comfyui_version":"0.43.2"}})) }),
            )
            .route(
                "/object_info/{node}",
                get(|Path(node): Path<String>, headers: HeaderMap| async move {
                    assert!(!headers.contains_key("x-al1s-meme-control"));
                    assert!(
                        ["AILab_QwenVL_Advanced", "ImageReceiver", "ShowText|pysssss"]
                            .contains(&node.as_str())
                    );
                    Json(json!({(node):{}}))
                }),
            ),
    )
    .await;
    let app = app(
        BotProxy::new("", "", "")
            .unwrap()
            .with_vision_fixture(address),
        fake_pool(),
    );
    let path = "/api/v1/bots/ai/local-vision/status";
    assert_eq!(
        call(&app, Method::GET, path, &[], "").await.status(),
        StatusCode::UNAUTHORIZED
    );
    let cookie = login(&app).await;
    let headers = [("cookie", cookie.as_str())];
    assert_eq!(
        body(
            call(&app, Method::GET, path, &headers, "").await,
            StatusCode::OK
        )
        .await["state"],
        "running"
    );
    assert_eq!(
        body(
            call(&app, Method::GET, &format!("{path}?other=1"), &headers, "").await,
            StatusCode::BAD_REQUEST
        )
        .await["detail"],
        "invalid_ai_query"
    );
    server.abort();
}

#[tokio::test]
#[ignore = "requires isolated migrated PostgreSQL"]
async fn worker_proxy_accepts_only_an_enabled_discord_identity() {
    let options: PgConnectOptions = std::env::var("AL1S_TEST_DATABASE_URL")
        .unwrap()
        .replace("postgresql+psycopg://", "postgresql://")
        .parse()
        .unwrap();
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    assert_eq!(options.get_host(), "127.0.0.1");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap();
    let service = Uuid::new_v4();
    let worker = Uuid::new_v4();
    sqlx::query("INSERT INTO bot_services(id,kind,name,enabled,row_version) VALUES($1,'discord_bridge',$1::uuid::text,true,1)")
        .bind(service).execute(&pool).await.unwrap();
    let (secret, hash) = crate::credentials::new_secret().await.unwrap();
    sqlx::query("INSERT INTO bot_worker_identities(id,service_id,credential_digest,credential_version,enabled) VALUES($1,$2,$3,1,true)")
        .bind(worker).bind(service).bind(hash).execute(&pool).await.unwrap();
    let credential = format!("Bearer {worker}.{secret}");
    let expected = credential.clone();
    let (address, server) = spawn(Router::new().route(
        "/api/v1/bots/worker/memes/catalog",
        get(move |headers: HeaderMap| async move {
            assert_eq!(headers[header::AUTHORIZATION], expected);
            assert_eq!(headers["x-al1s-meme-control"], TOKEN);
            Json(json!({"items":[]}))
        }),
    ))
    .await;
    let app = app(
        BotProxy::new(&format!("http://{address}"), "", TOKEN).unwrap(),
        pool.clone(),
    );
    let path = "/api/v1/bots/worker/memes/catalog";
    assert_eq!(
        body(
            call(&app, Method::GET, path, &[], "").await,
            StatusCode::UNAUTHORIZED
        )
        .await["code"],
        "invalid_bot_credential"
    );
    let headers = [("authorization", credential.as_str())];
    assert_eq!(
        body(
            call(&app, Method::GET, path, &headers, "").await,
            StatusCode::OK
        )
        .await["items"],
        json!([])
    );
    sqlx::query("UPDATE bot_services SET kind='onebot_gateway' WHERE id=$1")
        .bind(service)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        call(&app, Method::GET, path, &headers, "").await.status(),
        StatusCode::UNAUTHORIZED
    );
    sqlx::query("UPDATE bot_services SET kind='discord_bridge' WHERE id=$1")
        .bind(service)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE bot_worker_identities SET enabled=false WHERE id=$1")
        .bind(worker)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        call(&app, Method::GET, path, &headers, "").await.status(),
        StatusCode::UNAUTHORIZED
    );
    sqlx::query("DELETE FROM bot_worker_identities WHERE id=$1")
        .bind(worker)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM bot_services WHERE id=$1")
        .bind(service)
        .execute(&pool)
        .await
        .unwrap();
    server.abort();
}
