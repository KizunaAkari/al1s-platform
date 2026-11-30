use std::sync::Arc;

use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

use super::*;
use crate::http::{AdminSessions, RequestId, component_release_routes, operations_routes};
use crate::storage::seaweed_fixture;

const TOKEN: &str = "isolated-component-host-contract-token";
const PASSWORD: &str = "component-release-fixture-password";
const URL: &str = "/api/v1/components/releases";
const PACKAGE: &[u8] = b"component archive bytes used by the S3 fixture";

fn draft(id: Uuid, component: &str, repository: &str, version: &str) -> Value {
    json!({
        "release_id":id, "component":component, "version":version,
        "architecture":if component == "linux-terminal" { "arm64" } else { "amd64" },
        "size_bytes":PACKAGE.len(), "sha256":format!("{:x}",Sha256::digest(PACKAGE)),
        "candidate_image":format!("{repository}:{version}"), "expected_image_id":format!("sha256:{}", "a".repeat(64)),
        "native_version":version, "compatible_from":"*",
    })
}

#[test]
fn release_identity_validation_and_legacy_wire_fields() {
    let id = Uuid::new_v4();
    let input = draft(id, "platform", "al1s-platform", "1.0.0");
    let valid = |body: Value| {
        serde_json::from_value::<super::super::ReleaseInput>(body).is_ok_and(|input| input.valid())
    };
    assert!(valid(input.clone()));
    for (key, invalid) in [
        ("unknown", json!(false)),
        ("candidate_image", json!("al1s-platform:latest")),
        (
            "candidate_image",
            json!("registry.invalid/al1s-platform:1.0.0"),
        ),
        ("data_policy", json!("alembic")),
        ("maa_version", json!("5.0")),
        ("sha256", json!("A".repeat(64))),
        ("size_bytes", json!(5_i64 * 1024 * 1024 * 1024 + 1)),
    ] {
        let mut copy = input.clone();
        copy[key] = invalid;
        assert!(!valid(copy), "{key}");
    }
    let mut linux = draft(id, "linux-terminal", "al1s-terminal-next", "1.0.0");
    assert!(valid(linux.clone()));
    linux["architecture"] = json!("amd64");
    assert!(!valid(linux));
    let mut row = input;
    row["state"] = json!("verifying");
    row["created_at"] = json!("2026-11-30T14:00:00+00:00");
    row["row_version"] = json!(3);
    row["lease_until"] = json!("2026-11-30T14:30:00+00:00");
    let wire = serde_json::from_value::<Release>(row).unwrap().into_wire();
    assert_eq!(wire["release_id"], json!(id));
    assert_eq!(wire["source_kind"], "archive");
    assert_eq!(wire["data_policy"], "same-format");
    assert!(wire.get("lease_until").is_none());
}

#[test]
fn registry_publication_requires_the_reviewed_index_and_matching_host_proof() {
    let digest = "sha256:0b9e20fdda15db223eceff87b0afd51c82dee156ce3c49424f1eb7f417786cdd";
    let mut row = json!({
        "release_id":Uuid::new_v4(),
        "component":"qq-bot",
        "version":"8.3.2",
        "native_version":"8.3.2",
        "runtime_version":"2.13.0",
        "architecture":"amd64",
        "compatible_from":"8.1.9,8.3.2",
        "source_kind":"registry",
        "registry_digest":digest,
        "platform_manifest_digest":format!("sha256:{}", "b".repeat(64)),
        "runtime_artifact_digest":format!("sha256:{}", "c".repeat(64)),
        "state":"verifying",
        "created_at":"2026-11-30T14:00:00Z",
        "row_version":3
    });
    let proof = json!({
        "candidate_image":"al1s-plachta:qq-headed-8.3.2-abcdef0123456789",
        "expected_image_id":format!("sha256:{}", "a".repeat(64)),
        "role":"qq",
        "native_version":"8.3.2",
        "runtime_version":"2.13.0",
        "proof":true
    });
    let release = serde_json::from_value::<Release>(row.clone()).unwrap();
    let built = serde_json::from_value::<BuiltQqCandidate>(proof.clone()).unwrap();
    assert!(built.matches(&release));
    for (field, value) in [
        ("proof", json!(false)),
        ("role", json!("discord")),
        ("candidate_image", json!("al1s-plachta:latest")),
        ("native_version", json!("8.1.9")),
        ("runtime_version", json!("2.12.0")),
    ] {
        let mut changed = proof.clone();
        changed[field] = value;
        assert!(
            !serde_json::from_value::<BuiltQqCandidate>(changed)
                .unwrap()
                .matches(&release),
            "{field}"
        );
    }
    row["registry_digest"] = row["platform_manifest_digest"].clone();
    assert!(!built.matches(&serde_json::from_value::<Release>(row).unwrap()));
}

async fn send(
    app: &Router,
    method: Method,
    path: &str,
    cookie: Option<&str>,
    csrf: bool,
    body: Option<Value>,
) -> Response {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    if csrf {
        request = request.header("x-al1s-csrf", "1");
    }
    let body = body.map_or_else(Body::empty, |body| {
        request.headers_mut().unwrap().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        Body::from(body.to_string())
    });
    app.clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap()
}

async fn read(response: Response, expected: StatusCode) -> Value {
    let status = response.status();
    let body = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

async fn from_host(app: &Router, path: &str, token: &str, range: Option<&str>) -> Response {
    let mut request = Request::get(path).header(header::AUTHORIZATION, format!("Bearer {token}"));
    if let Some(range) = range {
        request = request.header(header::RANGE, range);
    }
    app.clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated migrated PostgreSQL and SeaweedFS"]
async fn archive_publish_preserves_authority_leases_ranges_and_legacy_linux_catalog() {
    let options: PgConnectOptions = std::env::var("AL1S_TEST_DATABASE_URL")
        .unwrap()
        .replace("postgresql+psycopg://", "postgresql://")
        .parse()
        .unwrap();
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    assert_eq!(options.get_host(), "127.0.0.1");
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options)
        .await
        .unwrap();
    let storage = seaweed_fixture("component-release")
        .await
        .expect("isolated SeaweedFS");
    let releases = Releases::new(pool.clone(), storage.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = InventoryHost::loopback_fixture(listener.local_addr().unwrap(), TOKEN);
    let admin = Arc::new(AdminSessions::new(PASSWORD, false, vec![]));
    let app = component_release_routes(admin.clone(), releases.clone(), Some(host.clone()))
        .merge(operations_routes(admin, std::path::PathBuf::new()))
        .layer(Extension(RequestId(HeaderValue::from_static(
            "component-release-fixture",
        ))));
    let login = send(
        &app,
        Method::POST,
        "/api/v1/auth/login",
        None,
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
    let identity = Uuid::new_v4();
    let version = format!("1.0.{}", &identity.simple().to_string()[..12]);
    let body = draft(identity, "linux-terminal", "al1s-terminal", &version);
    let content_path = format!("/api/v1/components/internal/releases/{identity}/content");
    let manifest_path = format!("/api/v1/components/internal/releases/{identity}");
    let upload_url = format!("{URL}/{identity}/upload");
    let publish_url = format!("{URL}/{identity}/publish");

    assert_eq!(
        send(
            &app,
            Method::GET,
            &format!("{URL}?component=linux-terminal"),
            None,
            false,
            None
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            &app,
            Method::POST,
            URL,
            Some(cookie),
            false,
            Some(body.clone())
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    for _ in 0..2 {
        let created = read(
            send(
                &app,
                Method::POST,
                URL,
                Some(cookie),
                true,
                Some(body.clone()),
            )
            .await,
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(
            (created["state"].as_str(), created["row_version"].as_i64()),
            (Some("draft"), Some(1))
        );
        assert_eq!(created["release_id"], json!(identity));
    }
    let mut collision = body.clone();
    collision["release_id"] = json!(Uuid::new_v4());
    assert_eq!(
        read(
            send(&app, Method::POST, URL, Some(cookie), true, Some(collision)).await,
            StatusCode::CONFLICT
        )
        .await["code"],
        "component_release_conflict"
    );
    let signed = read(
        send(&app, Method::POST, &upload_url, Some(cookie), true, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(signed["headers"]["x-amz-meta-sha256"], body["sha256"]);
    assert_eq!(signed["headers"]["Content-Type"], ARCHIVE_TYPE);
    let mut put = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .put(signed["url"].as_str().unwrap())
        .body(PACKAGE);
    for (name, value) in signed["headers"].as_object().unwrap() {
        put = put.header(name, value.as_str().unwrap());
    }
    let uploaded = put.send().await.unwrap();
    assert!(uploaded.status().is_success(), "{}", uploaded.status());

    assert_eq!(
        read(
            from_host(&app, &manifest_path, "wrong", None).await,
            StatusCode::UNAUTHORIZED
        )
        .await["code"],
        "invalid_component_host"
    );
    assert_eq!(
        read(
            from_host(&app, &manifest_path, TOKEN, None).await,
            StatusCode::CONFLICT
        )
        .await["code"],
        "component_version_unpublished"
    );
    assert_eq!(
        read(
            send(
                &app,
                Method::POST,
                &publish_url,
                Some(cookie),
                true,
                Some(json!({"row_version":2}))
            )
            .await,
            StatusCode::CONFLICT
        )
        .await["code"],
        "component_release_changed"
    );
    for _ in 0..2 {
        let queued = read(
            send(
                &app,
                Method::POST,
                &publish_url,
                Some(cookie),
                true,
                Some(json!({"row_version":1})),
            )
            .await,
            StatusCode::ACCEPTED,
        )
        .await;
        assert_eq!(
            (queued["state"].as_str(), queued["row_version"].as_i64()),
            (Some("queued"), Some(2))
        );
    }
    assert_eq!(
        read(
            send(&app, Method::POST, &upload_url, Some(cookie), true, None).await,
            StatusCode::CONFLICT
        )
        .await["code"],
        "component_upload_closed"
    );

    let job = releases.claim(Utc::now()).await.unwrap().unwrap();
    assert_eq!(job.release.input.release_id, identity);
    assert_eq!(job.release.row_version, 3);
    assert!(releases.claim(Utc::now()).await.unwrap().is_none());
    let fixture_app = app.clone();
    let probe_manifest = manifest_path.clone();
    let probe_content = content_path.clone();
    let ops = Router::new()
        .route(
            "/verify-release",
            post(
                move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
                    assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {TOKEN}"));
                    assert_eq!(body["release_id"], json!(identity));
                    let manifest = read(
                        from_host(&fixture_app, &probe_manifest, TOKEN, None).await,
                        StatusCode::OK,
                    )
                    .await;
                    assert_eq!(
                        (manifest["state"].as_str(), manifest["row_version"].as_i64()),
                        (Some("verifying"), Some(3))
                    );
                    let response =
                        from_host(&fixture_app, &probe_content, TOKEN, Some("bytes=1-5")).await;
                    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
                    assert_eq!(
                        response.headers()[header::CONTENT_RANGE],
                        format!("bytes 1-5/{}", PACKAGE.len())
                    );
                    assert_eq!(
                        &to_bytes(response.into_body(), 128).await.unwrap()[..],
                        &PACKAGE[1..=5]
                    );
                    axum::Json(json!({"state":"accepted","generation":3}))
                },
            ),
        )
        .route(
            "/verifications/{identity}",
            get(
                move |axum::extract::Path(id): axum::extract::Path<Uuid>,
                      axum::extract::Query(query): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| async move {
                    assert_eq!(id, identity);
                    assert_eq!(query["generation"], "3");
                    axum::Json(json!({"state":"completed","generation":3,"native_version":version}))
                },
            ),
        );
    let server = tokio::spawn(async move { axum::serve(listener, ops).await.unwrap() });
    let proof = releases.verify(&job, Some(&host)).await;
    assert!(matches!(proof, ResultProof::Archive));
    releases.finish(&job, proof, Utc::now()).await.unwrap();
    server.abort();
    let manifest = read(
        from_host(&app, &manifest_path, TOKEN, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        (manifest["state"].as_str(), manifest["row_version"].as_i64()),
        (Some("published"), Some(4))
    );
    assert!(manifest.get("lease_until").is_none());
    let mirror: (String, Uuid) =
        sqlx::query_as("SELECT state,blob_id FROM linux_releases WHERE id=$1")
            .bind(identity)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(mirror.0, "published");
    assert_eq!(manifest["blob_id"], json!(mirror.1));
    for bad in [
        "bytes=01-2",
        "bytes=2-",
        "bytes=5-1",
        "bytes=0-999999",
        "bytes=0-2,7-8",
    ] {
        assert_eq!(
            read(
                from_host(&app, &content_path, TOKEN, Some(bad)).await,
                StatusCode::BAD_REQUEST
            )
            .await["code"],
            "invalid_component_range"
        );
    }
    let response = from_host(&app, &content_path, TOKEN, Some("bytes=0-2")).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_TYPE], ARCHIVE_TYPE);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        response.headers()[header::ETAG],
        format!("\"sha256:{}\"", body["sha256"].as_str().unwrap())
    );
    assert_eq!(
        &to_bytes(response.into_body(), 128).await.unwrap()[..],
        &PACKAGE[..=2]
    );
    let other = Uuid::new_v4();
    let other_version = format!("1.0.{}", &other.simple().to_string()[..12]);
    let second = draft(other, "linux-terminal", "al1s-terminal", &other_version);
    read(
        send(&app, Method::POST, URL, Some(cookie), true, Some(second)).await,
        StatusCode::CREATED,
    )
    .await;
    let page = read(
        send(
            &app,
            Method::GET,
            &format!("{URL}?component=linux-terminal&limit=1"),
            Some(cookie),
            false,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(page["next_cursor"], json!(other));
    let page = read(
        send(
            &app,
            Method::GET,
            &format!("{URL}?component=linux-terminal&limit=1&cursor={other}"),
            Some(cookie),
            false,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(page["items"][0]["release_id"], json!(identity));
    assert!(page["next_cursor"].is_null());
    let page = read(
        send(
            &app,
            Method::GET,
            &format!("{URL}?component=platform&cursor={other}"),
            Some(cookie),
            false,
            None,
        )
        .await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(page["code"], "component_release_cursor_not_found");

    releases.publish(other, 1).await.ok().unwrap();
    let expired = releases.claim(Utc::now() - LEASE).await.unwrap().unwrap();
    let expired_path = format!("/api/v1/components/internal/releases/{other}");
    assert_eq!(
        read(
            from_host(&app, &expired_path, TOKEN, None).await,
            StatusCode::CONFLICT
        )
        .await["code"],
        "component_verification_expired"
    );
    assert!(releases.claim(Utc::now()).await.unwrap().is_none());
    releases
        .finish(&expired, ResultProof::Archive, Utc::now())
        .await
        .unwrap();
    let stale = releases.find(other).await.unwrap().unwrap().into_wire();
    assert_eq!(stale["state"], "failed");
    assert_eq!(stale["error_code"], "component_verification_interrupted");
    let retired: (String, String) = sqlx::query_as(
        "SELECT b.status,g.status FROM blob_objects b JOIN gc_jobs g ON g.blob_id=b.id WHERE b.id=$1",
    ).bind(expired.release.blob_id).fetch_one(&pool).await.unwrap();
    assert_eq!(retired, ("quarantined".to_owned(), "pending".to_owned()));

    // Keep the fixture compatible with shared CTest PostgreSQL runs.
    sqlx::query("DELETE FROM linux_releases WHERE id=$1")
        .bind(identity)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM component_releases WHERE id IN ($1,$2)")
        .bind(identity)
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM gc_jobs WHERE blob_id=$1")
        .bind(expired.release.blob_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM blob_objects WHERE id IN ($1,$2)")
        .bind(mirror.1)
        .bind(expired.release.blob_id)
        .execute(&pool)
        .await
        .unwrap();
}
