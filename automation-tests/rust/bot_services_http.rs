use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use chrono::{DateTime, Utc};
use tower::ServiceExt;

use super::*;

const BASE: &str = "/api/v1/bots";
const CIPHER_KEY: &str = "isolated-bot-cipher-fixture-key-value";

fn app(pool: PgPool) -> Router {
    let admin = Arc::new(AdminSessions::new(
        "isolated-bot-service-fixture",
        false,
        vec![],
    ));
    bot_service_routes(
        pool,
        admin.clone(),
        Arc::new(SecretCipher::new(CIPHER_KEY).unwrap()),
        Network::new("").unwrap(),
    )
    .merge(super::super::operations_routes(
        admin,
        std::path::PathBuf::new(),
    ))
    .layer(Extension(RequestId("bot-service-fixture".parse().unwrap())))
}

async fn login(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/auth/login")
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"password":"isolated-bot-service-fixture"}"#))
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

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (StatusCode, Option<String>, Value) {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let response = app
        .clone()
        .oneshot(
            request
                .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let tag = response
        .headers()
        .get(header::ETAG)
        .map(|value| value.to_str().unwrap().to_owned());
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (
        status,
        tag,
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    )
}

async fn create(app: &Router, cookie: &str, key: &str, body: &Value) -> (StatusCode, Value) {
    let (status, _, body) = call(
        app,
        Method::POST,
        &format!("{BASE}/services"),
        &[
            ("cookie", cookie),
            ("x-al1s-csrf", "1"),
            ("Idempotency-Key", key),
        ],
        Some(body),
    )
    .await;
    (status, body)
}

async fn get(app: &Router, path: &str, cookie: &str) -> (StatusCode, Value) {
    let (status, _, body) = call(app, Method::GET, path, &[("cookie", cookie)], None).await;
    (status, body)
}

#[tokio::test]
async fn bot_services_enforce_admin_and_worker_boundaries_before_database_access() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:9/component_test")
        .unwrap();
    let app = app(pool);
    let (status, _, body) = call(&app, Method::GET, &format!("{BASE}/services"), &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "admin_login_required");
    let (status, _, body) = call(
        &app,
        Method::POST,
        &format!("{BASE}/services"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "admin_csrf_rejected");
    let (status, _, body) = call(
        &app,
        Method::POST,
        &format!("{BASE}/workers/register"),
        &[],
        Some(&json!({"registration_code":"malformed"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "invalid_bot_registration_code");
    let (status, _, body) = call(
        &app,
        Method::POST,
        &format!("{BASE}/worker/heartbeat"),
        &[],
        Some(&json!({"receipt_event_id":Uuid::new_v4(),"status":"healthy"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "invalid_bot_credential");
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn bot_worker_registration_heartbeat_rotation_and_disable_preserve_transactional_state() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = app(pool.clone());
    let cookie = login(&app).await;
    let key = Uuid::new_v4().to_string();
    let service = enqueue::resource_id("bot-service", &key);
    let name = format!("fixture bot {service}");
    let request = json!({"kind":"discord_bridge","name":format!(" {name} ")});
    let (status, created) = create(&app, &cookie, &key, &request).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["service_id"], json!(service));
    assert_eq!(created["name"], name);
    assert_eq!(
        create(&app, &cookie, &key, &request).await,
        (status, created)
    );
    assert_eq!(
        create(
            &app,
            &cookie,
            &key,
            &json!({"kind":"onebot_gateway","name":name})
        )
        .await
        .1["code"],
        "bot_service_conflict"
    );
    let path = format!("{BASE}/services/{service}");
    let missing = Uuid::new_v4();
    assert_eq!(
        get(&app, &format!("{BASE}/services/{missing}"), &cookie)
            .await
            .1["code"],
        "bot_service_not_found"
    );
    let version = Uuid::new_v4();
    sqlx::query("INSERT INTO bot_config_versions(id,service_id,version_no,settings,config_hash) VALUES ($1,$2,1,$3,repeat('a',64))")
        .bind(version).bind(service).bind(json!({"profile":"fixture"})).execute(&pool).await.unwrap();
    let (status, found) = get(&app, &format!("{path}/config-versions/{version}"), &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(found["settings"]["profile"], "fixture");
    assert_eq!(found["secret_configured"], false);
    assert!(found.get("secret_id").is_none());
    let (_, empty) = get(&app, &format!("{path}/config-applications"), &cookie).await;
    assert_eq!(empty, json!({"items":[],"next_cursor":null}));
    let (status, _, grant) = call(
        &app,
        Method::POST,
        &format!("{path}/registration-grants"),
        &[("cookie", &cookie), ("x-al1s-csrf", "1")],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{grant}");
    let grant_id: Uuid = grant["grant_id"].as_str().unwrap().parse().unwrap();
    let registration = json!({"registration_code":grant["registration_code"]});
    let register = &format!("{BASE}/workers/register");
    let (a, b) = tokio::join!(
        call(&app, Method::POST, register, &[], Some(&registration)),
        call(&app, Method::POST, register, &[], Some(&registration))
    );
    let (registered, duplicate) = if a.0 == StatusCode::CREATED {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.2);
    assert_eq!(duplicate.0, StatusCode::CONFLICT);
    assert_eq!(duplicate.2["code"], "bot_registration_code_consumed");
    assert!(duplicate.2.get("credential").is_none());
    let identity: Uuid = registered.2["identity_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let before = format!("Bearer {}", registered.2["credential"].as_str().unwrap());
    let consumed:Uuid=sqlx::query_scalar("SELECT consumed_by_identity_id FROM bot_registration_grants WHERE id=$1 AND consumed_at IS NOT NULL")
        .bind(grant_id).fetch_one(&pool).await.unwrap();
    assert_eq!(consumed, identity);
    let heartbeat = &format!("{BASE}/worker/heartbeat");
    let report = json!({"receipt_event_id":Uuid::new_v4(),"config_version_id":version,"status":"healthy","diagnostics":{"fixture":1}});
    let (status, _, saved) = call(
        &app,
        Method::POST,
        heartbeat,
        &[("authorization", &before)],
        Some(&report),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["identity_id"], json!(identity));
    let mut edited = report.clone();
    edited["status"] = json!("unhealthy");
    assert_eq!(
        call(
            &app,
            Method::POST,
            heartbeat,
            &[("authorization", &before)],
            Some(&edited)
        )
        .await
        .2,
        saved
    );
    edited["diagnostics"] = json!({"nested":[{"private-token":"fixture-never-stored"}]});
    let (status, _, rejected) = call(
        &app,
        Method::POST,
        heartbeat,
        &[("authorization", &before)],
        Some(&edited),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rejected["code"], "bot_secret_in_settings");
    let (status, page) = get(&app, &format!("{path}/health-reports?limit=1"), &cookie).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"], json!([saved]));
    let token = page["next_cursor"].as_str().unwrap();
    let (_, following) = get(
        &app,
        &format!("{path}/health-reports?limit=1&cursor={token}"),
        &cookie,
    )
    .await;
    assert_eq!(following, json!({"items":[],"next_cursor":null}));

    let admin = [
        ("cookie", cookie.as_str()),
        ("x-al1s-csrf", "1"),
        ("If-Match", "1"),
    ];
    let (status, tag, rotated) = call(
        &app,
        Method::POST,
        &format!("{path}/credentials/rotate"),
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(tag.as_deref(), Some("\"2\""));
    assert_eq!(rotated["identity_id"], json!(identity));
    let current = format!("Bearer {}", rotated["credential"].as_str().unwrap());
    assert_ne!(before, current);
    assert_eq!(
        call(
            &app,
            Method::POST,
            heartbeat,
            &[("authorization", &before)],
            Some(&report)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            Method::POST,
            heartbeat,
            &[("authorization", &current)],
            Some(&report)
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(&app, Method::POST, &format!("{path}/disable"), &admin, None)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let admin = [
        ("cookie", cookie.as_str()),
        ("x-al1s-csrf", "1"),
        ("If-Match", "2"),
    ];
    let (status, tag, state) =
        call(&app, Method::POST, &format!("{path}/disable"), &admin, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tag.as_deref(), Some("\"3\""));
    assert_eq!(state["enabled"], false);
    assert_eq!(
        call(
            &app,
            Method::POST,
            heartbeat,
            &[("authorization", &current)],
            Some(&report)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let events:Vec<Value>=sqlx::query_scalar("SELECT payload FROM outbox_events WHERE aggregate_id IN ($1,$2) AND owner_module='information'")
        .bind(service).bind(grant_id).fetch_all(&pool).await.unwrap();
    assert_eq!(events.len(), 5);
    assert!(
        events
            .iter()
            .all(|row| row.get("credential").is_none() && row.get("registration_code").is_none())
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bot_health_reports WHERE service_id=$1")
            .bind(service)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn bot_service_and_configuration_history_pagination_preserve_scope_and_order() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = app(pool.clone());
    let cookie = login(&app).await;
    let first = Uuid::from_u128(u128::MAX - 8);
    let second = Uuid::from_u128(u128::MAX - 7);
    let after = Uuid::from_u128(u128::MAX - 9);
    let at: DateTime<Utc> = "2031-02-03T04:05:06.123456Z".parse().unwrap();
    sqlx::query("INSERT INTO bot_services(id,kind,name,enabled,row_version,created_at,updated_at) VALUES
        ($1,'discord_bridge',$1::uuid::text,true,1,$3,$3),($2,'onebot_gateway',$2::uuid::text,true,1,$3,$3)")
        .bind(first).bind(second).bind(at).execute(&pool).await.unwrap();
    let (_, page) = get(
        &app,
        &format!("{BASE}/services?after_id={after}&limit=1"),
        &cookie,
    )
    .await;
    assert_eq!(page["items"][0]["service_id"], json!(first));
    assert_eq!(page["next_cursor"], json!(first));
    let (_, page) = get(
        &app,
        &format!("{BASE}/services?after_id={first}&limit=1"),
        &cookie,
    )
    .await;
    assert_eq!(page["items"][0]["service_id"], json!(second));
    let versions: [Uuid; 2] = std::array::from_fn(|_| Uuid::new_v4());
    let mut ids: [Uuid; 2] = std::array::from_fn(|_| Uuid::new_v4());
    ids.sort_unstable_by(|a, b| b.cmp(a));
    sqlx::query(
        "INSERT INTO bot_config_versions(id,service_id,version_no,settings,config_hash,created_at)
        VALUES ($1,$3,1,'{}',repeat('a',64),$4),($2,$3,2,'{}',repeat('b',64),$4)",
    )
    .bind(versions[0])
    .bind(versions[1])
    .bind(first)
    .bind(at)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO bot_config_applications(id,service_id,config_version_id,status,requested_at,row_version)
        VALUES ($1,$3,$4,'pending',$6,1),($2,$3,$5,'pending',$6,1)")
        .bind(ids[0]).bind(ids[1]).bind(first).bind(versions[0]).bind(versions[1]).bind(at).execute(&pool).await.unwrap();
    let (status, error) = get(
        &app,
        &format!("{BASE}/services/{second}/config-versions/{}", versions[0]),
        &cookie,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "bot_config_not_found");
    let path = format!("{BASE}/services/{first}/config-applications");
    let (status, page) = get(&app, &format!("{path}?limit=1"), &cookie).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"][0]["application_id"], json!(ids[0]));
    let token = page_cursor::time_token(at, ids[0]);
    assert_eq!(page["next_cursor"], token);
    let (_, next) = get(&app, &format!("{path}?limit=1&cursor={token}"), &cookie).await;
    assert_eq!(next["items"][0]["application_id"], json!(ids[1]));
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn bot_config_replay_retention_and_settlement_preserve_scope_and_desired_pointer() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = app(pool.clone());
    let cookie = login(&app).await;
    let [service, other, gateway, identity, other_identity] =
        std::array::from_fn(|_| Uuid::new_v4());
    sqlx::query(
        "INSERT INTO bot_services(id,kind,name,enabled,row_version) VALUES
        ($1,'discord_bridge',$1::uuid::text,true,1),($2,'discord_bridge',$2::uuid::text,true,1),
        ($3,'onebot_gateway',$3::uuid::text,true,1)",
    )
    .bind(service)
    .bind(other)
    .bind(gateway)
    .execute(&pool)
    .await
    .unwrap();
    let (credential, digest) = crate::credentials::new_secret().await.unwrap();
    let (other_credential, other_digest) = crate::credentials::new_secret().await.unwrap();
    sqlx::query("INSERT INTO bot_worker_identities(id,service_id,credential_digest,credential_version,enabled)
        VALUES($1,$2,$3,1,true),($4,$5,$6,1,true)")
        .bind(identity).bind(service).bind(digest).bind(other_identity).bind(other).bind(other_digest).execute(&pool).await.unwrap();
    let authorization = format!("Bearer {identity}.{credential}");
    let other_auth = format!("Bearer {other_identity}.{other_credential}");
    let backend = [("authorization", authorization.as_str())];
    let key = Uuid::new_v4().to_string();
    let config_path = format!("{BASE}/services/{service}/config-versions");
    let admin = [
        ("cookie", cookie.as_str()),
        ("x-al1s-csrf", "1"),
        ("If-Match", "1"),
        ("Idempotency-Key", key.as_str()),
    ];
    let secret = "fixture-config-only-密钥";
    let request = json!({"settings":{"mode":"fixture","names":["测试"]},"secret":secret,"onebot_service_id":gateway});
    let mut unsafe_settings = request.clone();
    unsafe_settings["settings"]["api-token"] = json!("fixture-invalid-value");
    let (status, _, error) = call(
        &app,
        Method::POST,
        &config_path,
        &admin,
        Some(&unsafe_settings),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "bot_secret_in_settings");
    let first = call(&app, Method::POST, &config_path, &admin, Some(&request)).await;
    assert_eq!(first.0, StatusCode::CREATED, "{}", first.2);
    assert_eq!(first.1.as_deref(), Some("\"2\""));
    assert!(!first.2.to_string().contains(secret));
    assert_eq!(first.2["version"]["secret_configured"], true);
    let version: Uuid = first.2["version"]["config_version_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let application: Uuid = first.2["application"]["application_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(version, enqueue::resource_id("bot-config-version", &key));
    assert_eq!(
        application,
        enqueue::resource_id("bot-config-application", &key)
    );
    let expected_hash = al1s_maa::manifest_hash(
        &json!({"settings":request["settings"],"onebot_service_id":gateway,
        "secret_fingerprint":SecretCipher::new(CIPHER_KEY).unwrap().fingerprint(secret)}),
    );
    assert_eq!(first.2["version"]["config_hash"], expected_hash);
    assert_eq!(
        call(&app, Method::POST, &config_path, &admin, Some(&request)).await,
        first
    );
    let (status, _, error) = call(
        &app,
        Method::POST,
        &format!("{BASE}/services/{other}/config-versions"),
        &admin,
        Some(&request),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "idempotency_key_conflict");
    assert!(error.get("version").is_none());
    let worker = format!("{BASE}/worker/config");
    assert_eq!(
        call(&app, Method::GET, &worker, &[], None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            Method::GET,
            &worker,
            &[("authorization", &other_auth)],
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let (status, _, pending) = call(&app, Method::GET, &worker, &backend, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pending["application_id"], json!(application));
    assert_eq!(pending["secret"], secret);
    assert_eq!(pending["onebot_service_id"], json!(gateway));
    assert!(pending["linked_onebot"].is_null());
    let next_key = Uuid::new_v4().to_string();
    let admin = [
        ("cookie", cookie.as_str()),
        ("x-al1s-csrf", "1"),
        ("If-Match", "2"),
        ("Idempotency-Key", next_key.as_str()),
    ];
    let retain = json!({"settings":request["settings"],"onebot_service_id":gateway,"retain_secret_from_config_version_id":version});
    let second = call(&app, Method::POST, &config_path, &admin, Some(&retain)).await;
    assert_eq!(second.0, StatusCode::CREATED, "{}", second.2);
    let new_version: Uuid = second.2["version"]["config_version_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let new_application: Uuid = second.2["application"]["application_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(second.2["version"]["config_hash"], expected_hash);
    assert_eq!(second.2["version"]["version_no"], 2);
    let secrets: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT secret_id) FROM bot_config_versions WHERE service_id=$1",
    )
    .bind(service)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(secrets, 1);
    assert_eq!(
        call(&app, Method::GET, &worker, &backend, None).await.2["application_id"],
        json!(new_application)
    );
    let obsolete_result = format!("{BASE}/worker/config-applications/{application}/result");
    let receipt = Uuid::new_v4();
    let applied = json!({"receipt_event_id":receipt,"status":"applied","worker_instance_id":" fixture ","error_summary":"ignored"});
    let (status, _, result) = call(
        &app,
        Method::POST,
        &obsolete_result,
        &backend,
        Some(&applied),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["worker_instance_id"], "fixture");
    assert_eq!(result["status"], "applied");
    assert!(result["error_summary"].is_null());
    let path = format!("{BASE}/services/{service}");
    let (_, snapshot) = get(&app, &path, &cookie).await;
    assert!(snapshot["applied_config_version_id"].is_null());
    assert_eq!(snapshot["desired_config_version_id"], json!(new_version));
    let next_result = format!("{BASE}/worker/config-applications/{new_application}/result");
    let (status, _, error) = call(&app, Method::POST, &next_result, &backend, Some(&applied)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "bot_receipt_event_conflict");
    let mut applied = applied;
    applied["receipt_event_id"] = json!(Uuid::new_v4());
    let result = call(&app, Method::POST, &next_result, &backend, Some(&applied)).await;
    assert_eq!(result.0, StatusCode::OK, "{}", result.2);
    assert_eq!(
        call(&app, Method::POST, &next_result, &backend, Some(&applied)).await,
        result
    );
    assert_eq!(
        call(
            &app,
            Method::POST,
            &next_result,
            &[("authorization", &other_auth)],
            Some(&applied)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&app, Method::GET, &worker, &backend, None).await.0,
        StatusCode::NO_CONTENT
    );
    let (_, snapshot) = get(&app, &path, &cookie).await;
    assert_eq!(snapshot["applied_config_version_id"], json!(new_version));
    assert_eq!(snapshot["row_version"], 4);
}
