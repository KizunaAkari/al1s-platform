use std::{
    sync::Arc,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    body::{Body, to_bytes},
    extract::Path,
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use sha2::{Digest, Sha256};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tower::ServiceExt;

use super::*;
use crate::http::{AdminSessions, RequestId, bot_update_routes, operations_routes};
use crate::storage::Storage;

const ROOT: &str = "/api/v1/bots/updates";
const TOKEN: &str = "loopback-inventory-bot-updates-fixture";
const PASSWORD: &str = "bot-update-fixture-admin";
const REVIEWED: &str = "sha256:0b9e20fdda15db223eceff87b0afd51c82dee156ce3c49424f1eb7f417786cdd";

fn expected_digest(body: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(body.as_bytes()))
}

fn fixture_manifest() -> String {
    json!({"manifests":[
        {"platform":{"os":"linux","architecture":"arm64"},"digest":format!("sha256:{}","a".repeat(64))},
        {"platform":{"os":"linux","architecture":"amd64"},"digest":format!("sha256:{}","b".repeat(64))}
    ]}).to_string()
}

fn inventory() -> Value {
    json!({"items":[
        {"component":"qq-bot","version":"8.3.2","architecture":"amd64","status":"healthy",
            "runtime_version":"2.13.0","qq_protocol_mode":"pmhq","qq_client_version":"3.2.5",
            "qq_identity":{"configured":true},"qq_quant_v1":true,"source_identity":"d".repeat(64)},
        {"component":"discord-bot","version":"2.0","architecture":"amd64","status":"unhealthy"}
    ]})
}

async fn fixtures() -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<AtomicUsize>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let redirected = Arc::new(AtomicUsize::new(0));
    let seen = redirected.clone();
    let app = Router::new()
        .route(
            "/inventory",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {TOKEN}"));
                Json(inventory())
            }),
        )
        .route(
            "/releases",
            get(|| async {
                Json(json!([
                    {"tag_name":"v8.3.2","draft":false,"prerelease":false,
                     "published_at":"2026-11-20T14:04:03Z","body":"星".repeat(4001)},
                    {"tag_name":"v8.4.1","draft":false,"prerelease":false},
                    {"tag_name":"v8.4.2","draft":false,"prerelease":false},
                    {"tag_name":"v8.4.3","draft":false,"prerelease":true},
                    {"tag_name":"v8.4.4","draft":true,"prerelease":false},
                    {"tag_name":"v9.0.0","draft":false,"prerelease":false}
                ]))
            }),
        )
        .route(
            "/token",
            get(|| async { Json(json!({"token":"only-for-registry"})) }),
        )
        .route(
            "/v2/linyuchen/llbot/manifests/{version}",
            get(
                |Path(version): Path<String>, headers: HeaderMap| async move {
                    assert_eq!(headers[header::AUTHORIZATION], "Bearer only-for-registry");
                    assert!(
                        headers[header::ACCEPT]
                            .to_str()
                            .unwrap()
                            .contains("manifest.list.v2+json")
                    );
                    if version == "8.4.2" {
                        return (StatusCode::FOUND, [(header::LOCATION, "/unexpected")])
                            .into_response();
                    }
                    let body = fixture_manifest();
                    let digest = match version.as_str() {
                        "8.3.2" => expected_digest(&body),
                        "8.4.1" => format!("sha256:{}", "c".repeat(64)),
                        _ => panic!("unexpected manifest request {version}"),
                    };
                    ([("docker-content-digest", digest)], body).into_response()
                },
            ),
        )
        .route(
            "/unexpected",
            get(move || async move {
                seen.fetch_add(1, Ordering::Relaxed);
                StatusCode::BAD_REQUEST
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, server, redirected)
}

#[tokio::test]
async fn qq_discovery_checks_body_digests_and_keeps_the_fixed_linux_manifest() {
    let (address, server, redirected) = fixtures().await;
    let digest = format!("sha256:{}", "f".repeat(64));
    let rows = OfficialQqSource::loopback(address)
        .check("2.13.0", &digest)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.native_version, "8.3.2");
    assert_eq!(row.registry_digest, expected_digest(&fixture_manifest()));
    assert_eq!(
        row.platform_manifest_digest,
        format!("sha256:{}", "b".repeat(64))
    );
    assert_eq!(row.runtime_artifact_digest, digest);
    assert_eq!(row.source_notes.chars().count(), 4000);
    assert!(row.source_url.ends_with("/releases/tag/v8.3.2"));
    assert_eq!(redirected.load(Ordering::Relaxed), 0);
    server.abort();
}

async fn request(
    app: &Router,
    method: Method,
    path: &str,
    cookie: &str,
    csrf: bool,
    revision: Option<&str>,
    body: Option<Value>,
) -> Response {
    let mut request = Request::builder().method(method).uri(path);
    if !cookie.is_empty() {
        request = request.header(header::COOKIE, cookie);
    }
    if csrf {
        request = request.header("x-al1s-csrf", "1");
    }
    if let Some(revision) = revision {
        request = request.header(header::IF_MATCH, revision);
    }
    let body = match body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    app.clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap()
}

async fn read(response: Response, status: StatusCode) -> Value {
    let actual = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    assert_eq!(actual, status, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

async fn isolated_pool() -> PgPool {
    let options: PgConnectOptions = std::env::var("AL1S_TEST_DATABASE_URL")
        .unwrap()
        .replace("postgresql+psycopg://", "postgresql://")
        .parse()
        .unwrap();
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    assert_eq!(options.get_host(), "127.0.0.1");
    PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated migrated PostgreSQL"]
async fn bot_updates_freeze_discovery_page_by_version_and_queue_only_reviewed_sources() {
    let pool = isolated_pool().await;
    let storage = Storage::new(
        "http://127.0.0.1:1",
        "unused-fixture-bucket".into(),
        "fixture".into(),
        "fixture".into(),
        Duration::from_secs(1),
    )
    .unwrap();
    let releases = Releases::new(pool.clone(), storage);
    let (address, server, _) = fixtures().await;
    let host = InventoryHost::loopback_fixture(address, TOKEN);
    let runtime_digest = format!("sha256:{}", "f".repeat(64));
    let mut updates = BotUpdates::new(
        releases.clone(),
        Some(host),
        "2.13.0".into(),
        runtime_digest.clone(),
    )
    .unwrap();
    updates.source = OfficialQqSource::loopback(address);
    let admin = Arc::new(AdminSessions::new(PASSWORD, false, vec![]));
    let app = bot_update_routes(admin.clone(), updates)
        .merge(operations_routes(admin, std::path::PathBuf::new()))
        .layer(Extension(RequestId(HeaderValue::from_static(
            "bot-update-fixture",
        ))));
    let login = request(
        &app,
        Method::POST,
        "/api/v1/auth/login",
        "",
        true,
        None,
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
    let qq = format!("{ROOT}/qq");
    let check = format!("{qq}/check");
    assert_eq!(
        request(&app, Method::GET, &qq, "", false, None, None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(&app, Method::POST, &check, cookie, false, None, None)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let current = read(
        request(&app, Method::GET, &qq, cookie, false, None, None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(current["runtime_version"], "2.13.0");
    assert_eq!(current["current"]["target"]["bot_alias"], "qq");
    assert_eq!(current["current"]["qq_protocol_mode"], "pmhq");
    assert_eq!(current["current"]["qq_identity"]["configured"], true);
    assert_eq!(current["current"]["qq_quant_v1"], true);
    assert_eq!(current["current"]["qq_freqtrade_futures_v1"], false);
    let discord = read(
        request(
            &app,
            Method::GET,
            &format!("{ROOT}/discord"),
            cookie,
            false,
            None,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(discord["current"]["status"], "unhealthy");

    let first = read(
        request(&app, Method::POST, &check, cookie, true, None, None).await,
        StatusCode::OK,
    )
    .await;
    let checked = read(
        request(&app, Method::POST, &check, cookie, true, None, None).await,
        StatusCode::OK,
    )
    .await;
    let discovered = first["items"][0]["release_id"].as_str().unwrap();
    assert_eq!(checked["items"][0]["release_id"], discovered);
    assert_eq!(checked["items"][0]["state"], "draft");
    let prepare = format!("{qq}/candidates/{discovered}/prepare");
    assert_eq!(
        read(
            request(&app, Method::POST, &prepare, cookie, true, Some("1"), None).await,
            StatusCode::CONFLICT
        )
        .await["code"],
        "qq_data_format_unverified"
    );

    let mut candidate = Candidate {
        native_version: "8.3.2".into(),
        registry_digest: REVIEWED.into(),
        platform_manifest_digest: format!("sha256:{}", "b".repeat(64)),
        runtime_artifact_digest: runtime_digest,
        runtime_version: "2.13.0".into(),
        source_url: "https://github.com/LLOneBot/LuckyLilliaBot/releases/tag/v8.3.2".into(),
        source_published_at: None,
        source_notes: String::new(),
    };
    let change = releases.freeze_qq_candidates(&[candidate.clone()]).await;
    assert!(matches!(
        change,
        Err(ApiError::Conflict("qq_candidate_changed", _))
    ));
    candidate.runtime_version = "2.10.0".into();
    let reviewed = releases
        .freeze_qq_candidates(&[candidate.clone()])
        .await
        .ok()
        .unwrap();
    let ready = reviewed["items"][0]["release_id"].as_str().unwrap();
    let prepare = format!("{qq}/candidates/{ready}/prepare");
    assert_eq!(
        read(
            request(
                &app,
                Method::POST,
                &prepare,
                cookie,
                true,
                Some("\"1\""),
                None
            )
            .await,
            StatusCode::BAD_REQUEST
        )
        .await["detail"],
        "row_version_required"
    );
    let queued = read(
        request(&app, Method::POST, &prepare, cookie, true, Some("1"), None).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["row_version"], 2);
    assert!(queued["blob_id"].is_null());

    candidate.runtime_version = "2.9.0".into();
    let older = releases
        .freeze_qq_candidates(&[candidate])
        .await
        .ok()
        .unwrap();
    let older = older["items"][0]["release_id"].as_str().unwrap();
    let first = read(
        request(
            &app,
            Method::GET,
            &format!("{qq}/versions?limit=2"),
            cookie,
            false,
            None,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(first["items"][0]["runtime_version"], "2.13.0");
    assert_eq!(first["items"][1]["runtime_version"], "2.10.0");
    assert_eq!(first["next_cursor"], ready);
    let second = read(
        request(
            &app,
            Method::GET,
            &format!("{qq}/versions?limit=2&cursor={ready}"),
            cookie,
            false,
            None,
            None,
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(second["items"][0]["runtime_version"], "2.9.0");
    assert!(second["next_cursor"].is_null());
    let cross = read(
        request(
            &app,
            Method::GET,
            &format!("{ROOT}/discord/versions?cursor={ready}"),
            cookie,
            false,
            None,
            None,
        )
        .await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(cross["code"], "bot_release_cursor_not_found");

    let keys: Vec<Uuid> = [discovered, ready, older]
        .into_iter()
        .map(|value| value.parse().unwrap())
        .collect();
    sqlx::query("DELETE FROM component_releases WHERE id=ANY($1)")
        .bind(keys)
        .execute(&pool)
        .await
        .unwrap();
    server.abort();
}
