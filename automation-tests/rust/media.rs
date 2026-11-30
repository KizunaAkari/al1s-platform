use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use axum::Extension;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower::ServiceExt;
use uuid::Uuid;

use super::{claim_request, delete_batch, retention, settle_request};
use crate::http::{AdminSessions, RequestId, maintenance_routes};
use crate::storage::Storage;

#[test]
fn screenshot_expiration_preserves_python_capture_ownership_and_legacy_ids() {
    let tree = json!({
        "modules": [
            {"result": {"success": false, "failure_screenshot": {"artifact_id": Uuid::from_u128(1)}}},
            {"result": {"success": true, "failure_screenshot": {"artifact_id": Uuid::from_u128(2)}}},
            {"extra": [
                {"artifact_kind": "screenshot", "artifact_id": Uuid::from_u128(3)},
                {"artifact_kind": "log", "artifact_id": Uuid::from_u128(4)},
                {"artifact_kind": "screenshot", "artifact_id": "garbage",
                 "ignored": {"artifact_kind": "screenshot", "artifact_id": Uuid::from_u128(5)}},
            ]},
        ],
        "other": {"artifact_kind": "screenshot", "artifact_id": Uuid::from_u128(3)},
    });
    let diagnostic = json!([tree, {"failure_screenshot": {"artifact_id": Uuid::from_u128(6)}}]);
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut process = Command::new(python).args([
        "-I", "-B", "-X", "utf8", "-c",
        concat!(
            "import json,sys\n",
            "sys.path.insert(0,sys.argv[1])\n",
            "from al1s.execution.task_captures import task_captures\n",
            "print(json.dumps([sorted(str(x.artifact_id) for x in task_captures(d)) for d in json.load(sys.stdin)]))",
        ),
    ]).arg(base).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    process
        .stdin
        .take()
        .unwrap()
        .write_all(diagnostic.to_string().as_bytes())
        .unwrap();
    let result = process.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let reference: Value = serde_json::from_slice(&result.stdout).unwrap();
    let observed: Vec<_> = diagnostic
        .as_array()
        .unwrap()
        .iter()
        .map(retention::captures)
        .collect();
    assert_eq!(serde_json::to_value(observed).unwrap(), reference);
    assert_eq!(
        reference,
        json!([
            [Uuid::from_u128(1), Uuid::from_u128(3)],
            [Uuid::from_u128(6)]
        ])
    );
}

#[tokio::test]
async fn manual_cleanup_requires_csrf_and_admin_before_touching_the_database() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:9/component_test")
        .unwrap();
    let app = maintenance_routes(
        AdminSessions::new("fixture-password", false, vec![]).into(),
        pool,
    )
    .layer(Extension(RequestId("test".parse().unwrap())));
    let path = "/api/v1/system/maintenance/storage/cleanup";
    for (csrf, expected) in [
        (None, StatusCode::FORBIDDEN),
        (Some("1"), StatusCode::UNAUTHORIZED),
    ] {
        let mut request = Request::post(path);
        if let Some(csrf) = csrf {
            request = request.header("x-al1s-csrf", csrf);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
}

#[tokio::test]
#[ignore = "requires a reachable migrated component_test fixture"]
async fn media_worker_preserves_references_and_retries() {
    let url =
        std::env::var("AL1S_TEST_DATABASE_URL").expect("configure the isolated test database");
    let options: PgConnectOptions = url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse()
        .unwrap_or_else(|_| panic!("invalid test database URL"));
    assert_eq!(options.get_database(), Some("component_test"));
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TEMP TABLE gc_jobs (LIKE public.gc_jobs INCLUDING ALL);
         CREATE TEMP TABLE blob_objects (LIKE public.blob_objects INCLUDING ALL);
         CREATE TEMP TABLE storage_gc_requests (LIKE public.storage_gc_requests INCLUDING ALL);
         CREATE TEMP TABLE meme_template_version_blobs (blob_id uuid);
         CREATE TEMP TABLE meme_assets (blob_id uuid);
         CREATE TEMP TABLE lineup_recognitions (blob_id uuid);
         CREATE TEMP TABLE linux_releases (blob_id uuid);
         CREATE TEMP TABLE component_releases (blob_id uuid);
         CREATE TEMP TABLE terminal_artifacts (blob_id uuid);
         CREATE TEMP TABLE maa_script_version_blobs (blob_id uuid);
         CREATE TEMP TABLE maa_quick_test_blobs (blob_id uuid);
         CREATE TEMP TABLE execution_snapshot_blobs (blob_id uuid);
         INSERT INTO blob_objects (id, sha256, size_bytes, media_type, object_key, status, row_version, ready_at)
             SELECT lpad(n::text, 32, '0')::uuid, repeat(n::text, 64), 16,
                    'image/png', 'gc-' || n, 'ready', 1, now()
             FROM generate_series(1, 3) AS n;
         INSERT INTO gc_jobs (id, blob_id, status, attempt_count, available_at, row_version)
             SELECT gen_random_uuid(), id, 'pending', 0, now() - INTERVAL '1 hour', 1 FROM blob_objects;
         INSERT INTO meme_assets (blob_id) VALUES ('00000000-0000-0000-0000-000000000003');",
    ).execute(&pool).await.unwrap();
    let first =
        serde_json::to_value(crate::maintenance::request_cleanup(&pool).await.unwrap()).unwrap();
    let duplicate =
        serde_json::to_value(crate::maintenance::request_cleanup(&pool).await.unwrap()).unwrap();
    assert_eq!(first, duplicate);
    let request = claim_request(&pool).await.unwrap().unwrap();
    assert_eq!(first["id"], request.0.to_string());

    let router = axum::Router::new()
        .route(
            "/test-bucket/gc-1",
            axum::routing::delete(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/test-bucket/gc-2",
            axum::routing::delete(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        )
        .route(
            "/test-bucket/gc-3",
            axum::routing::delete(|| async { StatusCode::IM_A_TEAPOT }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
    let storage = Storage::new(
        &endpoint,
        "test-bucket".to_owned(),
        "fixture".to_owned(),
        "fixture-only-key".to_owned(),
        Duration::from_secs(3),
    )
    .unwrap();
    let (_shutdown, stop) = watch::channel(false);
    let outcome = delete_batch(&pool, &storage, &stop).await.unwrap();
    assert_eq!(
        (
            outcome.claimed,
            outcome.deleted,
            outcome.failed,
            outcome.stale
        ),
        (2, 1, 1, 0)
    );
    settle_request(&pool, request.0, request.1, Some(&outcome))
        .await
        .unwrap();
    let settled =
        serde_json::to_value(crate::maintenance::latest_cleanup(&pool).await.unwrap()).unwrap();
    assert_eq!(
        (settled["status"].as_str(), settled["failed"].as_i64()),
        (Some("completed"), Some(1))
    );
    let blobs = sqlx::query_as::<_, (String, String, i32)>(
        "SELECT b.status, j.status, j.attempt_count FROM blob_objects b JOIN gc_jobs j ON j.blob_id = b.id ORDER BY b.id",
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(
        blobs,
        [
            ("deleted".into(), "completed".into(), 0),
            ("deleting".into(), "pending".into(), 1),
            ("ready".into(), "pending".into(), 0),
        ]
    );
    let error =
        sqlx::query_scalar::<_, String>("SELECT last_error_type FROM gc_jobs WHERE blob_id = $1")
            .bind(Uuid::from_u128(2))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(error, "ClientError");
    handle.abort();
}
