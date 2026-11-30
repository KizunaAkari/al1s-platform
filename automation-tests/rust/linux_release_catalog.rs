use std::sync::Arc;

use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{HeaderValue, Method, Request, StatusCode, header},
};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

use super::*;
use crate::http::{AdminSessions, RequestId, linux_release_routes, operations_routes};
use crate::storage::seaweed_fixture;

const ROOT: &str = "/api/v1/releases/linux";
const PASSWORD: &str = "linux-release-catalog-fixture";
const PACKAGE: &[u8] = b"legacy Linux release verified bytes";

fn draft(id: Uuid, version: &str, sha: &str) -> Value {
    json!({
        "release_id":id,"version":version,"size_bytes":PACKAGE.len(),"sha256":sha,
        "candidate_image":format!("al1s-terminal-next:{version}"),
        "expected_image_id":format!("sha256:{}","c".repeat(64))
    })
}

#[test]
fn release_validation_retains_legacy_version_and_immutable_image_contract() {
    let good = draft(Uuid::new_v4(), "1.2.3-rc_1", &"a".repeat(64));
    let input: Input = serde_json::from_value(good.clone()).unwrap();
    assert!(input.valid());
    assert_eq!(json!(input)["architecture"], "arm64");
    for (field, value) in [
        ("version", json!("1.2.3+2")),
        (
            "candidate_image",
            json!("registry.invalid/al1s-terminal-next:v1"),
        ),
        ("sha256", json!("A".repeat(64))),
        ("expected_image_id", json!("a".repeat(64))),
        ("size_bytes", json!(5_i64 * 1024 * 1024 * 1024 + 1)),
    ] {
        let mut invalid = good.clone();
        invalid[field] = value;
        assert!(
            !serde_json::from_value::<Input>(invalid).unwrap().valid(),
            "{field}"
        );
    }
    let mut invalid = good;
    invalid["architecture"] = json!("amd64");
    assert!(serde_json::from_value::<Input>(invalid).is_err());
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    cookie: &str,
    csrf: bool,
    body: Option<Value>,
) -> axum::response::Response {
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

async fn read(response: axum::response::Response, status: StatusCode) -> Value {
    let actual = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    assert_eq!(status, actual, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

async fn stage(app: &Router, id: Uuid, cookie: &str, bytes: &'static [u8], sha: &str) {
    let upload = format!("{ROOT}/{id}/upload");
    let signed = read(
        call(app, Method::POST, &upload, cookie, true, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(signed["method"], "PUT");
    assert_eq!(signed["headers"]["Content-Type"], ARCHIVE_TYPE);
    assert_eq!(signed["headers"]["x-amz-meta-sha256"], sha);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut put = client.put(signed["url"].as_str().unwrap()).body(bytes);
    for (name, value) in signed["headers"].as_object().unwrap() {
        put = put.header(name, value.as_str().unwrap());
    }
    let response = put.send().await.unwrap();
    let status = response.status();
    assert!(
        status.is_success(),
        "signed fixture PUT failed with {status}: {}",
        response.text().await.unwrap()
    );
}

#[tokio::test]
#[ignore = "requires isolated migrated PostgreSQL and SeaweedFS"]
async fn signed_publish_reuses_verified_bytes_and_collects_only_staging_objects() {
    let options: PgConnectOptions = std::env::var("AL1S_TEST_DATABASE_URL")
        .unwrap()
        .replace("postgresql+psycopg://", "postgresql://")
        .parse()
        .unwrap();
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    assert_eq!(options.get_host(), "127.0.0.1");
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect_with(options)
        .await
        .unwrap();
    let storage = seaweed_fixture("legacy-release")
        .await
        .expect("isolated SeaweedFS");
    let releases = LinuxReleases::new(pool.clone(), storage.clone());
    let admin = Arc::new(AdminSessions::new(PASSWORD, false, vec![]));
    let app = linux_release_routes(admin.clone(), releases.clone())
        .merge(operations_routes(admin, std::path::PathBuf::new()))
        .layer(Extension(RequestId(HeaderValue::from_static(
            "linux-release-catalog-fixture",
        ))));
    let login = call(
        &app,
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
    assert_eq!(
        call(&app, Method::GET, ROOT, "", false, None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&app, Method::POST, ROOT, cookie, false, Some(json!({})))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &app,
            Method::GET,
            &format!("{ROOT}?limit=101"),
            cookie,
            false,
            None
        )
        .await
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let broken = Uuid::new_v4();
    let checksum = format!("{:x}", Sha256::digest(PACKAGE));
    let identity = |id: Uuid| draft(id, &format!("p0-{}", id.simple()), &checksum);
    let first_body = identity(first);
    let mut mutable = first_body.clone();
    mutable["candidate_image"] = json!("al1s-terminal-next:stable");
    assert_eq!(
        read(
            call(&app, Method::POST, ROOT, cookie, true, Some(mutable)).await,
            StatusCode::BAD_REQUEST
        )
        .await["code"],
        "reserved_image_tag"
    );

    for payload in [
        first_body.clone(),
        first_body.clone(),
        identity(second),
        identity(broken),
    ] {
        let result = read(
            call(&app, Method::POST, ROOT, cookie, true, Some(payload)).await,
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(result["state"], "draft");
        assert!(result.get("lease_until").is_none());
    }
    let mut conflict = first_body;
    conflict["release_id"] = json!(second);
    assert_eq!(
        read(
            call(&app, Method::POST, ROOT, cookie, true, Some(conflict)).await,
            StatusCode::CONFLICT
        )
        .await["code"],
        "release_identity_conflict"
    );

    let bad_package = b"Legacy Linux release verified bytes";
    assert_eq!(bad_package.len(), PACKAGE.len());
    for (id, bytes) in [
        (first, PACKAGE),
        (second, PACKAGE),
        (broken, bad_package.as_slice()),
    ] {
        stage(&app, id, cookie, bytes, &checksum).await;
        let endpoint = format!("{ROOT}/{id}/publish");
        let queued = read(
            call(
                &app,
                Method::POST,
                &endpoint,
                cookie,
                true,
                Some(json!({"row_version":1})),
            )
            .await,
            StatusCode::ACCEPTED,
        )
        .await;
        assert_eq!(queued["state"], "queued");
        let replay = read(
            call(
                &app,
                Method::POST,
                &endpoint,
                cookie,
                true,
                Some(json!({"row_version":1})),
            )
            .await,
            StatusCode::ACCEPTED,
        )
        .await;
        assert_eq!(replay["row_version"], queued["row_version"]);
        releases.work_once().await.unwrap();
    }
    let (a, object_key) = releases.published(first).await.ok().unwrap();
    let (b, reused_key) = releases.published(second).await.ok().unwrap();
    assert_eq!(a.blob_id, b.blob_id);
    assert_eq!(object_key, reused_key);
    let failed = read(
        call(
            &app,
            Method::GET,
            &format!("{ROOT}/{broken}"),
            cookie,
            false,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["error_code"], "release_verification_failed");
    assert!(failed["blob_id"].is_null());

    let id_set = [first, second, broken];
    let page = read(
        call(
            &app,
            Method::GET,
            &format!("{ROOT}?offset=1&limit=1"),
            cookie,
            false,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(page["items"][0]["release_id"], json!(second));
    sqlx::query(
        "UPDATE linux_releases SET staging_cleanup_at=now()-interval '1 second' WHERE id=$1",
    )
    .bind(first)
    .execute(&pool)
    .await
    .unwrap();
    releases.work_once().await.unwrap();
    assert!(storage.get_range(&staging_key(first), 0, 0).await.is_err());
    assert!(storage.get_range(&staging_key(second), 0, 0).await.is_ok());
    assert!(storage.get_range(&staging_key(broken), 0, 0).await.is_ok());
    let (download, size, sha) = releases.read_range(first, 1, 4).await.ok().unwrap();
    assert_eq!(&download, &PACKAGE[1..=4]);
    assert_eq!(size, PACKAGE.len() as i64);
    assert_eq!(sha, checksum);
    let deferred = sqlx::query_scalar::<_, bool>(
        "SELECT staging_cleanup_at>now()+interval '23 hours' FROM linux_releases WHERE id=$1",
    )
    .bind(first)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(deferred);

    let audits = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM audit_logs WHERE target_type='linux_release' AND target_id=ANY($1)",
    )
    .bind(id_set.as_slice())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audits, 9);
    let blobs = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM blob_objects WHERE sha256=$1 AND object_key LIKE 'linux-releases/%'",
    )
    .bind(&checksum)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(blobs.len(), 3);
    for statement in [
        "DELETE FROM audit_logs WHERE target_type='linux_release' AND target_id=ANY($1)",
        "DELETE FROM linux_releases WHERE id=ANY($1)",
    ] {
        sqlx::query(statement)
            .bind(id_set.as_slice())
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM gc_jobs WHERE blob_id=ANY($1)")
        .bind(blobs.as_slice())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM blob_objects WHERE id=ANY($1)")
        .bind(blobs.as_slice())
        .execute(&pool)
        .await
        .unwrap();
}
