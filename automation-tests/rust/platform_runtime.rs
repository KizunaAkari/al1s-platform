use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::routing::head;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::oneshot;
use tower::ServiceExt;
use uuid::Uuid;

use super::config::Config;
use crate::http::{AdminSessions, serve_frontend};
use crate::retained_logs::{Filter, LogScope, Source, read_page};
use crate::storage::{Storage, StorageError};

#[tokio::test]
async fn vue_navigation_caches_neither_index_nor_deep_links_and_preserves_errors() {
    let dir = std::env::temp_dir().join(format!("al1s-static-{}", Uuid::new_v4()));
    fs::create_dir_all(dir.join("assets")).unwrap();
    fs::write(dir.join("index.html"), "<html>AL1S fixture</html>").unwrap();
    fs::write(dir.join("assets/app.js"), "console.log('loaded')").unwrap();
    let app = serve_frontend(Router::new(), dir.clone()).unwrap();
    for (path, expected, mime) in [
        ("/", StatusCode::OK, Some("text/html")),
        (
            "/systems/operations/logs",
            StatusCode::OK,
            Some("text/html"),
        ),
        ("/index.html", StatusCode::OK, Some("text/html")),
        ("/assets/app.js", StatusCode::OK, Some("text/javascript")),
        ("/assets/missing", StatusCode::NOT_FOUND, None),
        ("/missing.png", StatusCode::NOT_FOUND, None),
        (
            "/api/v1/unknown",
            StatusCode::NOT_FOUND,
            Some("application/json"),
        ),
    ] {
        let request = Request::get(path).body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected, "{path}");
        if let Some(media_type) = mime {
            assert!(
                response.headers()[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with(media_type)
            );
        }
        if mime == Some("text/html") {
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert!(
                to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap()
                    .ends_with(b"</html>")
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[derive(Default)]
struct Bucket {
    exists: AtomicBool,
    rejects: AtomicBool,
    create_calls: AtomicUsize,
}

#[tokio::test]
async fn s3_initialization_creates_once_signs_requests_and_preserves_access_errors() {
    let bucket = Arc::new(Bucket::default());
    let gateway = Router::new()
        .route(
            "/test-bucket/",
            head(
                |State(bucket): State<Arc<Bucket>>, headers: axum::http::HeaderMap| async move {
                    assert!(
                        headers[header::AUTHORIZATION]
                            .to_str()
                            .unwrap()
                            .starts_with("AWS4-HMAC-SHA256 Credential=fixture/")
                    );
                    if bucket.rejects.load(Ordering::Relaxed) {
                        StatusCode::FORBIDDEN
                    } else if bucket.exists.load(Ordering::Relaxed) {
                        StatusCode::OK
                    } else {
                        StatusCode::NOT_FOUND
                    }
                },
            )
            .put(|State(bucket): State<Arc<Bucket>>| async move {
                bucket.create_calls.fetch_add(1, Ordering::Relaxed);
                bucket.exists.store(true, Ordering::Relaxed);
                StatusCode::OK
            }),
        )
        .route(
            "/test-bucket/known",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                assert!(
                    headers[header::AUTHORIZATION]
                        .to_str()
                        .unwrap()
                        .contains("SignedHeaders=")
                );
                match headers[header::RANGE].to_str().unwrap() {
                    "bytes=1-3" => (StatusCode::PARTIAL_CONTENT, "bcd"),
                    "bytes=0-3" => (StatusCode::PARTIAL_CONTENT, "shorter contract"),
                    _ => (StatusCode::RANGE_NOT_SATISFIABLE, ""),
                }
            }),
        )
        .fallback(
            |method: axum::http::Method, uri: axum::http::Uri| async move {
                eprintln!("unhandled synthetic S3 request: {method} {uri}");
                StatusCode::BAD_REQUEST
            },
        )
        .with_state(bucket.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, gateway).await.unwrap() });
    let storage = Storage::new(
        &endpoint,
        "test-bucket".to_owned(),
        "fixture".to_owned(),
        "fixture-only-key".to_owned(),
        Duration::from_secs(3),
    )
    .unwrap();
    assert_eq!(storage.ensure_bucket().await, Ok(()));
    assert_eq!(storage.ensure_bucket().await, Ok(()));
    assert_eq!(bucket.create_calls.load(Ordering::Relaxed), 1);
    assert_eq!(storage.get_range("known", 1, 3).await.unwrap(), b"bcd");
    assert_eq!(
        storage.get_range("known", 0, 3).await,
        Err(StorageError::Rejected)
    );
    bucket.rejects.store(true, Ordering::Relaxed);
    assert_eq!(storage.ensure_bucket().await, Err(StorageError::Rejected));
    assert_eq!(bucket.create_calls.load(Ordering::Relaxed), 1);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    assert_eq!(
        storage.ensure_bucket().await,
        Err(StorageError::Unavailable)
    );
}

#[tokio::test]
async fn slow_object_requests_do_not_share_the_short_bucket_probe_deadline() {
    let gateway = Router::new()
        .route(
            "/test-bucket/",
            head(|| async {
                tokio::time::sleep(Duration::from_millis(450)).await;
                StatusCode::OK
            }),
        )
        .route(
            "/test-bucket/slow",
            axum::routing::put(|body: Body| async move {
                assert_eq!(
                    to_bytes(body, 8 * 1024 * 1024).await.unwrap().len(),
                    8 * 1024 * 1024
                );
                tokio::time::sleep(Duration::from_millis(450)).await;
                StatusCode::OK
            })
            .get(|| async {
                tokio::time::sleep(Duration::from_millis(450)).await;
                (StatusCode::PARTIAL_CONTENT, "bcd")
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, gateway).await.unwrap() });
    let storage = Storage::new(
        &endpoint,
        "test-bucket".to_owned(),
        "fixture".to_owned(),
        "fixture-only-key".to_owned(),
        Duration::from_millis(150),
    )
    .unwrap();
    assert_eq!(storage.check().await, Err(StorageError::Unavailable));
    assert_eq!(
        storage
            .put_object("slow", "application/octet-stream", vec![0; 8 * 1024 * 1024])
            .await,
        Ok(())
    );
    assert_eq!(storage.get_range("slow", 1, 3).await.unwrap(), b"bcd");
    server.abort();
}

#[tokio::test]
async fn terminal_blob_requests_enforce_range_and_existing_scrypt_format() {
    use crate::credentials::verify_secret;
    use crate::http::{RequestId, bot_rule_routes, terminal_blob_routes};

    let digest = concat!(
        "scrypt$16384$8$1$AAECAwQFBgcICQoLDA0ODw==$",
        "3FKKjeXgSriITKBPnrOL0S2T2_SIZMkFC1gcEyU2m80=",
    );
    // This vector is generated by the original hashlib.scrypt format.
    assert!(verify_secret("al1s-terminal-fixture", digest));
    assert!(!verify_secret("wrong-secret", digest));
    assert!(!verify_secret(
        "al1s-terminal-fixture",
        &digest.replace("16384", "65536")
    ));

    let database = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:9/component_test")
        .unwrap();
    let app = terminal_blob_routes(
        database.clone(),
        Storage::new(
            "http://127.0.0.1:9",
            "test-bucket".to_owned(),
            "fixture".to_owned(),
            "fixture-only-key".to_owned(),
            Duration::from_secs(1),
        )
        .unwrap(),
    )
    .merge(bot_rule_routes(
        database,
        std::sync::Arc::new(
            crate::secret_cipher::SecretCipher::new("fixture-key-for-platform-route-tests")
                .unwrap(),
        ),
        Default::default(),
    ))
    .layer(axum::Extension(RequestId(
        "fixture-request".parse().unwrap(),
    )));
    let path = "/api/v1/terminal/blobs/00000000-0000-0000-0000-000000000001";
    for (range, status, code) in [
        ("bytes=1-", StatusCode::BAD_REQUEST, "blob_range_required"),
        ("bytes=01-8", StatusCode::BAD_REQUEST, "blob_range_required"),
        (
            "bytes=0-8",
            StatusCode::UNAUTHORIZED,
            "invalid_terminal_credential",
        ),
    ] {
        let request = Request::get(path)
            .header(header::RANGE, range)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], code);
        assert_eq!(body["request_id"], "fixture-request");
    }
    let request = Request::get("/api/v1/bots/worker/forward-rules")
        .header(
            header::AUTHORIZATION,
            "bearer 00000000-0000-0000-0000-000000000001.fixture",
        )
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "invalid_bot_credential");
}

#[tokio::test]
async fn cold_start_keeps_udp_live_and_drains_it_when_dependencies_are_unavailable() {
    let scratch = std::env::temp_dir().join(format!("al1s-startup-{}", Uuid::new_v4()));
    let dependency = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dependency = dependency.local_addr().unwrap();
    let http = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let (stop, signal) = oneshot::channel();
    let config = Config {
        http,
        udp,
        logs: scratch.clone(),
        frontend: None,
        service: "al1s-platform-backend".to_owned(),
        version: "fixture".to_owned(),
        environment: "test".to_owned(),
        admin: AdminSessions::new("fixture-password", false, vec![]),
        browser_origins: vec![],
        editor: crate::editor::Config::new("fixture-notification-key-at-least-32-bytes", "", "")
            .unwrap(),
        database: sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(250))
            .connect_lazy(&format!("postgresql://fixture@{dependency}/component_test"))
            .unwrap(),
        storage: Storage::new(
            &format!("http://{dependency}"),
            "test-bucket".to_owned(),
            "fixture".to_owned(),
            "fixture-only-key".to_owned(),
            Duration::from_millis(250),
        )
        .unwrap(),
        mqtt: crate::mqtt::Broker {
            host: "127.0.0.1".to_owned(),
            port: dependency.port(),
            transport: rumqttc::Transport::Tcp,
            timeout: Duration::from_secs(1),
            admin: ("fixture".into(), "fixture".into()),
            publisher: ("fixture".into(), "fixture".into()),
        },
        worker_interval: Duration::from_secs(1),
        heartbeat_timeout: chrono::TimeDelta::seconds(90),
        notifications: crate::notification::Config::new(
            "fixture-notification-key-at-least-32-bytes",
            "",
        )
        .unwrap(),
        mqtt_session: crate::mqtt::session::SessionConfig::new(
            "mqtt-fixture.invalid".to_owned(),
            1883,
            false,
            "fixture-mqtt-signing-key-at-least-32-bytes".to_owned(),
            3600,
        )
        .unwrap(),
        permit_signer: crate::delivery::PermitSigner::new(
            "fixture-only-key-for-local-scheduler".to_owned(),
            86400,
        )
        .unwrap(),
        timeout: Duration::from_millis(250),
        component_host: None,
        terminal_hosts: Default::default(),
        component_status_key: "fixture-mqtt-session-key-at-least-32-bytes".to_owned(),
        bot_control: None,
        bot_network: crate::bot_services::runtime::Network::new("").unwrap(),
        bot_proxy: crate::bot_proxy::BotProxy::new("", "", "").unwrap(),
        qq_runtime_version: String::new(),
        qq_runtime_digest: String::new(),
    };
    let app = tokio::spawn(super::serve_config(config, async move {
        signal.await.map_err(|_| "test failed to request shutdown")
    }));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let base = format!("http://{http}/api/v1");
    let live = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(response) = client
                .get(format!("{base}/system/health/live"))
                .send()
                .await
            {
                break response;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(live.status(), StatusCode::OK);
    assert_eq!(
        client
            .get(format!("{base}/system/health/ready"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        client
            .get(format!("{base}/auth/session"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let raw = format!(
        "<12>1 {} - al1s/al1s-platform-db - - - startup fixture",
        chrono::Utc::now().to_rfc3339()
    );
    sender.send_to(raw.as_bytes(), udp).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let logs = read_page(
                &scratch,
                LogScope::Platform,
                Source::Postgres,
                Filter::All,
                chrono::Utc::now(),
            )
            .unwrap();
            if !logs.items.is_empty() {
                assert_eq!(logs.items[0].message, "startup fixture");
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), app)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let retained = read_page(
        &scratch,
        LogScope::Platform,
        Source::Postgres,
        Filter::All,
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(retained.items.len(), 1);
    assert_eq!(retained.items[0].message, "startup fixture");
    fs::remove_dir_all(scratch).unwrap();
}
