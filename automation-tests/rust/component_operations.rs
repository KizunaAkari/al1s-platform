use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Extension, Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Query},
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

use super::*;
use crate::http::{AdminSessions, RequestId, component_operation_routes, operations_routes};
use crate::storage::Storage;

const TOKEN: &str = "component-operations-loopback-fixture-token";
const PASSWORD: &str = "component-operations-fixture-password";

#[test]
fn operation_inputs_and_receipts_are_scoped_and_monotonic() {
    let upgrade: Upgrade = serde_json::from_value(json!({
        "component":"platform",
        "target":{"kind":"platform"},
        "release_id":"00000000-0000-0000-0000-000000000001",
        "expected_source":"a".repeat(64),
        "idempotency_key":"升级 fixture"
    }))
    .unwrap();
    assert_eq!(
        upgrade.request_hash(),
        "9edf358eabc11ac5fd0b3eb2077c8bd5913b1f8a268fca0cf2a5330e71ff2ad7",
        "the persisted Python Pydantic request hash must remain replayable",
    );
    let bad_target = json!({"kind":"platform","terminal_id":Uuid::new_v4()});
    assert!(
        !serde_json::from_value::<Target>(bad_target)
            .unwrap()
            .valid()
    );
    let bot = serde_json::from_value::<Target>(json!({"kind":"bot","bot_alias":"qq"})).unwrap();
    assert!(bot.valid() && bot.matches(Component::QqBot) && !bot.matches(Component::DiscordBot));

    let finish = Receipt {
        state: State::Succeeded,
        ..Receipt::default()
    };
    assert!(matches!(
        finish.validate_transition(State::Verifying),
        Err(ApiError::Conflict("component_result_unproven", _))
    ));
    let proof = Receipt {
        state: State::FailedSafe,
        proof: true,
        ..Receipt::default()
    };
    assert!(proof.validate_transition(State::Unknown).is_ok());
    let stale = Receipt {
        state: State::Preparing,
        ..Receipt::default()
    };
    assert!(matches!(
        stale.validate_transition(State::Switching),
        Err(ApiError::Conflict("component_receipt_stale", _))
    ));
    assert!(matches!(
        stale.validate_transition(State::Unknown),
        Err(ApiError::Conflict("component_result_unknown", _))
    ));
}

pub(super) async fn call(
    app: &Router,
    method: Method,
    path: &str,
    cookie: &str,
    csrf: bool,
    body: Option<Value>,
) -> Response {
    let mut request = Request::builder().method(method).uri(path);
    if !cookie.is_empty() {
        request = request.header(header::COOKIE, cookie);
    }
    if csrf {
        request = request.header("x-al1s-csrf", "1");
    }
    let body = if let Some(body) = body {
        request = request.header(header::CONTENT_TYPE, "application/json");
        Body::from(body.to_string())
    } else {
        Body::empty()
    };
    app.clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap()
}

pub(super) async fn read(response: Response, expected: StatusCode) -> Value {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

async fn callback(app: &Router, id: Uuid, token: &str) -> Response {
    app.clone()
        .oneshot(
            Request::get(format!("/api/v1/components/internal/operations/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated migrated PostgreSQL"]
async fn reservation_preflight_and_reconciliation_preserve_the_ops_contract() {
    let options: PgConnectOptions = std::env::var("AL1S_TEST_DATABASE_URL")
        .unwrap()
        .replace("postgresql+psycopg://", "postgresql://")
        .parse()
        .unwrap();
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    assert_eq!(options.get_host(), "127.0.0.1");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .unwrap();
    let storage = Storage::new(
        "http://127.0.0.1:1",
        "unused-fixture-bucket".to_owned(),
        "fixture".to_owned(),
        "fixture".to_owned(),
        Duration::from_secs(1),
    )
    .unwrap();
    let releases = Releases::new(pool.clone(), storage.clone());
    let release = Uuid::new_v4();
    let blob = Uuid::new_v4();
    let source = "b".repeat(64);
    sqlx::query("INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,ready_at,row_version)
        VALUES ($1,$2,1,'application/x-tar',$3,'ready',now(),1)")
        .bind(blob).bind(format!("{:x}",Sha256::digest(blob.as_bytes()))).bind(format!("fixture/{blob}"))
        .execute(&pool).await.unwrap();
    let release_body = json!({
        "release_id":release, "component":"platform", "architecture":"amd64",
        "version":format!("2.0.{}", &release.simple().to_string()[..12]),
        "native_version":"2.0.0", "compatible_from":"1",
        "size_bytes":1,"sha256":"a".repeat(64),"candidate_image":"al1s-platform:p0-fixture",
        "expected_image_id":format!("sha256:{}", "c".repeat(64))
    });
    releases
        .create(serde_json::from_value(release_body).unwrap())
        .await
        .ok()
        .unwrap();
    sqlx::query(
        "UPDATE component_releases SET state='published',published_at=now(),blob_id=$1 WHERE id=$2",
    )
    .bind(blob)
    .bind(release)
    .execute(&pool)
    .await
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = InventoryHost::loopback_fixture(listener.local_addr().unwrap(), TOKEN);
    let admin = Arc::new(AdminSessions::new(PASSWORD, false, vec![]));
    let service = Operations::new(
        pool.clone(),
        releases,
        TerminalMaintenance::new(
            pool.clone(),
            crate::linux_releases::LinuxReleases::new(pool.clone(), storage),
            Default::default(),
        ),
        Some(host),
        "fallback-fixture-key-only",
    );
    let browser = component_operation_routes(admin.clone(), service.clone())
        .merge(operations_routes(admin, std::path::PathBuf::new()))
        .layer(Extension(RequestId(HeaderValue::from_static(
            "operation-http-fixture",
        ))));
    let calls = Arc::new(AtomicUsize::new(0));
    let sent = calls.clone();
    let fixture_browser = browser.clone();
    let source_for_host = source.clone();
    let posted_id = Arc::new(OnceLock::new());
    let sent_id = posted_id.clone();
    let endpoint = Router::new()
        .route("/inventory", get(move |headers: HeaderMap, Query(input): Query<std::collections::HashMap<String,String>>| async move {
            assert_eq!(headers[header::AUTHORIZATION],format!("Bearer {TOKEN}"));
            assert_eq!(input["include_bots"],"false");
            Json(json!({"items":[
                {"component":"invalid"},
                {"component":"platform","version":"1.7.1","architecture":"amd64",
                 "status":"healthy","source_identity":source_for_host}
            ]}))
        }))
        .route("/operations", post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers[header::AUTHORIZATION],format!("Bearer {TOKEN}"));
            sent.fetch_add(1,Ordering::Relaxed);
            let id = body["operation_id"].as_str().unwrap().parse::<Uuid>().unwrap();
            sent_id.set(id).unwrap();
            let payload = read(callback(&fixture_browser,id,TOKEN).await,StatusCode::OK).await;
            assert_eq!(payload["operation"]["state"], "accepted");
            assert!(payload["operation"]["status_token"].is_null());
            assert_eq!(payload["release"]["release_id"], json!(release));
            StatusCode::SERVICE_UNAVAILABLE
        }))
        .route("/operations/{identity}/reconcile", post(move |headers: HeaderMap, Path(identity): Path<Uuid>| async move {
            assert_eq!(headers[header::AUTHORIZATION],format!("Bearer {TOKEN}"));
            Json(json!({
                "operation_id":identity,"state":"failed_safe","stage":"reconciled",
                "proof":true,"recovery_point":"fixture-recovery-point"
            }))
        }));
    let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });

    let login = call(
        &browser,
        Method::POST,
        "/api/v1/auth/login",
        "",
        true,
        Some(json!({"password":PASSWORD})),
    )
    .await;
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let target = json!({"kind":"platform"});
    let preflight_input = json!({"target":target,"release_id":release});
    let preflight_path = "/api/v1/components/preflight";
    assert_eq!(
        call(
            &browser,
            Method::POST,
            preflight_path,
            cookie,
            false,
            Some(preflight_input.clone())
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let preflight = read(
        call(
            &browser,
            Method::POST,
            preflight_path,
            cookie,
            true,
            Some(preflight_input.clone()),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(preflight["expected_source"], source);
    assert_eq!(preflight["allowed"], true);

    let path = "/api/v1/components/upgrades";
    let body = json!({"component":"platform","target":target,"release_id":release,
        "expected_source":source,"idempotency_key":Uuid::new_v4().to_string()});
    let (one, two) = tokio::join!(
        call(
            &browser,
            Method::POST,
            path,
            cookie,
            true,
            Some(body.clone())
        ),
        call(
            &browser,
            Method::POST,
            path,
            cookie,
            true,
            Some(body.clone())
        ),
    );
    let mut first = read(one, StatusCode::ACCEPTED).await;
    let second = read(two, StatusCode::ACCEPTED).await;
    assert_eq!(first["operation_id"], second["operation_id"]);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let id = *posted_id.get().unwrap();
    let detail = format!("/api/v1/components/operations/{id}");
    first = read(
        call(&browser, Method::GET, &detail, cookie, false, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(first["state"], "unknown");
    assert_eq!(first["error_code"], "component_submission_unconfirmed");
    let raw = URL_SAFE_NO_PAD
        .decode(first["status_token"].as_str().unwrap())
        .unwrap();
    let (payload, end) = raw.split_at(raw.len() - 33);
    let mut mac = Hmac::<Sha256>::new_from_slice(TOKEN.as_bytes()).unwrap();
    mac.update(payload);
    assert_eq!(end[0], b'.');
    mac.verify_slice(&end[1..]).unwrap();
    let wire = std::str::from_utf8(payload).unwrap();
    let expires: i64 = wire
        .strip_prefix(&format!("component-status-v1:{id}:"))
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=2700).contains(&(expires - Utc::now().timestamp())));
    assert_eq!(
        callback(&browser, id, "incorrect").await.status(),
        StatusCode::UNAUTHORIZED
    );

    let locked = read(
        call(
            &browser,
            Method::POST,
            preflight_path,
            cookie,
            true,
            Some(preflight_input),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(locked["reasons"], json!(["component_active_work"]));
    {
        let mut tx = pool.begin().await.unwrap();
        let result = crate::scheduler::control::admit_work(&mut tx, None, None).await;
        assert!(matches!(
            result,
            Err(crate::scheduler::control::Error::Conflict(
                "component_under_maintenance",
                _
            ))
        ));
        tx.rollback().await.unwrap();
    }
    assert!(matches!(
        repository::settle(
            &pool,
            id,
            Receipt {
                state: State::Succeeded,
                ..Receipt::default()
            },
            None
        )
        .await,
        Err(ApiError::Conflict("component_result_unproven", _)),
    ));
    let mut collision = body;
    collision["expected_source"] = json!("d".repeat(64));
    assert_eq!(
        read(
            call(&browser, Method::POST, path, cookie, true, Some(collision)).await,
            StatusCode::CONFLICT
        )
        .await["code"],
        "component_operation_identity_conflict"
    );
    let reconcile_path = format!("{detail}/reconcile");
    let final_row = read(
        call(
            &browser,
            Method::POST,
            &reconcile_path,
            cookie,
            true,
            Some(json!({})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(final_row["state"], "failed_safe");
    assert_eq!(final_row["recovery_point"], "fixture-recovery-point");
    {
        let mut tx = pool.begin().await.unwrap();
        crate::scheduler::control::admit_work(&mut tx, None, None)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
    }
    let replay = read(
        call(
            &browser,
            Method::POST,
            &reconcile_path,
            cookie,
            true,
            Some(json!({})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(replay["row_version"], final_row["row_version"]);
    let filtered = format!("/api/v1/components/operations?bot_alias=qq&cursor={id}");
    assert_eq!(
        read(
            call(&browser, Method::GET, &filtered, cookie, false, None).await,
            StatusCode::NOT_FOUND
        )
        .await["code"],
        "component_operation_cursor_not_found"
    );
    let page = read(
        call(
            &browser,
            Method::GET,
            "/api/v1/components/operations",
            cookie,
            false,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert!(
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["operation_id"] == json!(id) && row["status_token"].is_null())
    );

    server.abort();
    sqlx::query("DELETE FROM component_operations WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM component_releases WHERE id=$1")
        .bind(release)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM blob_objects WHERE id=$1")
        .bind(blob)
        .execute(&pool)
        .await
        .unwrap();
}
