use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use tokio::sync::Notify;

use super::*;

const TOKEN: &str = "bot-probe-fixture-token-not-an-account-secret";
const KEY: &str = "bot-probe-fixture-master-key-not-for-production";

#[derive(Default)]
struct Fixture {
    mode: AtomicUsize,
    target_hits: AtomicUsize,
    entered: Notify,
    release: Notify,
}

async fn discord(State(fixture): State<Arc<Fixture>>, headers: HeaderMap) -> Response {
    assert_eq!(headers[header::AUTHORIZATION], format!("Bot {TOKEN}"));
    match fixture.mode.load(Ordering::SeqCst) {
        0 => Json(json!({"id":"123456789012345678","token":"upstream-private"})).into_response(),
        1 => (StatusCode::UNAUTHORIZED, "upstream-private").into_response(),
        2 => (StatusCode::TOO_MANY_REQUESTS, "upstream-private").into_response(),
        3 => Redirect::temporary("/redirected").into_response(),
        _ => Json(json!({"id":123456789012345678u64})).into_response(),
    }
}

async fn mock(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    (url, task)
}

#[tokio::test]
async fn bot_network_keeps_loopback_ui_and_maps_discord_failures_without_redirects() {
    assert_eq!(
        safe_ui("https://127.0.0.1:9443"),
        Some("https://127.0.0.1:9443")
    );
    for invalid in [
        "http://localhost:9443",
        "https://localhost/redirect",
        "https://localhost.evil.test",
        "https://localhost@other.test",
        "https://localhost/?q=1",
        "https://localhost/#other",
        "https://127.1/",
        "https://localhost/../",
        "https://[::1]/",
    ] {
        assert!(safe_ui(invalid).is_none());
    }
    let fixture = Arc::new(Fixture::default());
    let app = Router::new()
        .route("/identity", get(discord))
        .route(
            "/redirected",
            get(|State(fixture): State<Arc<Fixture>>| async move {
                fixture.target_hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({"id":"123456789012345678"}))
            }),
        )
        .with_state(fixture.clone());
    let (root, server) = mock(app).await;
    let network = Network {
        discord: Url::parse(&format!("{root}/identity")).unwrap(),
        ..Network::new("").unwrap()
    };
    let result = network
        .discord_application_id(&format!(" {TOKEN} "))
        .await
        .ok()
        .unwrap();
    assert_eq!(result, json!({"application_id":"123456789012345678"}));
    assert!(matches!(
        network.discord_application_id("too short").await,
        Err(Error::Invalid("invalid_discord_token", _))
    ));
    for (mode, expected, code) in [
        (1, 422, "discord_token_rejected"),
        (2, 429, "discord_rate_limited"),
        (3, 502, "discord_lookup_failed"),
        (4, 502, "discord_lookup_failed"),
    ] {
        fixture.mode.store(mode, Ordering::SeqCst);
        let result = network.discord_application_id(TOKEN).await;
        assert!(
            matches!(result,Err(Error::External(status,value,_)) if status==expected && value==code)
        );
    }
    assert_eq!(fixture.target_hits.load(Ordering::SeqCst), 0);
    server.abort();
}

async fn bot(pool: &PgPool, kind: &str, enabled: bool) -> Uuid {
    let service = Uuid::new_v4();
    sqlx::query("INSERT INTO bot_services(id,kind,name,enabled,row_version) VALUES($1,$2,$1::uuid::text,$3,1)")
        .bind(service).bind(kind).bind(enabled).execute(pool).await.unwrap();
    service
}

async fn config(
    pool: &PgPool,
    service: Uuid,
    no: i32,
    settings: &Value,
    secret: Option<Uuid>,
) -> (Uuid, Uuid) {
    let version = Uuid::new_v4();
    let application = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO bot_config_versions(id,service_id,version_no,settings,secret_id,config_hash)
        VALUES($1,$2,$3,$4,$5,repeat('a',64))",
    )
    .bind(version)
    .bind(service)
    .bind(no)
    .bind(settings)
    .bind(secret)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO bot_config_applications(id,service_id,config_version_id,status,requested_at,row_version)
        VALUES($1,$2,$3,'pending',now(),1)").bind(application).bind(service).bind(version).execute(pool).await.unwrap();
    sqlx::query("UPDATE bot_services SET desired_config_version_id=$2 WHERE id=$1")
        .bind(service)
        .bind(version)
        .execute(pool)
        .await
        .unwrap();
    (version, application)
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn bot_runtime_status_uses_fresh_heartbeat_and_applied_configuration() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let cipher = SecretCipher::new(KEY).unwrap();
    let network = Network::new("").unwrap();
    let disabled = bot(&pool, "discord_bridge", false).await;
    let service = bot(&pool, "discord_bridge", true).await;
    assert_eq!(
        status_for(&pool, &cipher, &network, disabled)
            .await
            .ok()
            .unwrap()["state"],
        "disabled"
    );
    assert_eq!(
        status_for(&pool, &cipher, &network, service)
            .await
            .ok()
            .unwrap()["state"],
        "unconfigured"
    );
    let (version, _) = config(&pool, service, 1, &json!({}), None).await;
    sqlx::query("UPDATE bot_services SET applied_config_version_id=$2 WHERE id=$1")
        .bind(service)
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
    let no_report = status_for(&pool, &cipher, &network, service)
        .await
        .ok()
        .unwrap();
    assert_eq!(no_report["reason_code"], "discord_heartbeat_missing");
    let identity = Uuid::new_v4();
    sqlx::query("INSERT INTO bot_worker_identities(id,service_id,credential_digest,credential_version,enabled) VALUES($1,$2,'fixture',1,true)")
        .bind(identity).bind(service).execute(&pool).await.unwrap();
    let now = Utc::now();
    for (seconds, reported, diagnostics, state, reason, error) in [
        (
            120,
            Some(version),
            json!({"discord_ready":true}),
            "offline",
            "discord_heartbeat_stale",
            None,
        ),
        (
            20,
            None,
            json!({"discord_ready":true}),
            "offline",
            "discord_config_mismatch",
            None,
        ),
        (
            15,
            Some(version),
            json!({"shutting_down":true,"discord_ready":true}),
            "offline",
            "discord_stopping",
            None,
        ),
        (
            10,
            Some(version),
            json!({"discord_ready":false,"runtime_error_code":"discord_connection_error"}),
            "offline",
            "discord_disconnected",
            Some("discord_connection_error"),
        ),
        (
            5,
            Some(version),
            json!({"discord_ready":true,"runtime_error_code":"private-upstream-value"}),
            "online",
            "online",
            None,
        ),
    ] {
        sqlx::query("INSERT INTO bot_health_reports(id,receipt_event_id,service_id,identity_id,config_version_id,status,diagnostics,reported_at)
            VALUES(gen_random_uuid(),gen_random_uuid(),$1,$2,$3,'healthy',$4,$5)")
            .bind(service).bind(identity).bind(reported).bind(diagnostics).bind(now-TimeDelta::seconds(seconds)).execute(&pool).await.unwrap();
        let result = status_for(&pool, &cipher, &network, service)
            .await
            .ok()
            .unwrap();
        assert_eq!(result["state"], state);
        assert_eq!(result["reason_code"], reason);
        assert_eq!(result["error_code"], json!(error));
        assert!(result["observed_at"].is_string());
    }
}

async fn gateway(
    State(fixture): State<Arc<Fixture>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Json(body): Json<Value>,
) -> Response {
    assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {TOKEN}"));
    assert_eq!(body, json!({}));
    if uri.path().ends_with("get_status") {
        return Json(json!({"status":"ok","retcode":0,"data":{"online":true,"good":true}}))
            .into_response();
    }
    let mode = fixture.mode.load(Ordering::SeqCst);
    if mode == 2 {
        fixture.entered.notify_one();
        fixture.release.notified().await;
    }
    let user = if mode == 0 { json!(true) } else { json!(12345) };
    Json(json!({"status":"ok","retcode":0,"data":{"user_id":user}})).into_response()
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn gateway_probe_records_typed_outcomes_and_cannot_apply_a_replaced_candidate() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let cipher = SecretCipher::new(KEY).unwrap();
    let network = Network::new("").unwrap();
    let fixture = Arc::new(Fixture::default());
    let app = Router::new()
        .route("/gateway/get_status", post(gateway))
        .route("/gateway/get_login_info", post(gateway))
        .with_state(fixture.clone());
    let (root, server) = mock(app).await;
    let service = bot(&pool, "onebot_gateway", true).await;
    let key = Uuid::new_v4();
    sqlx::query("INSERT INTO encrypted_secrets(id,purpose,ciphertext,key_id,row_version) VALUES($1,$2,$3,$4,1)")
        .bind(key).bind(format!("bot_service:{service}")).bind(cipher.encrypt(TOKEN)).bind(&cipher.key_id).execute(&pool).await.unwrap();
    let settings = json!({"ONEBOT_BASE_URL":format!("{root}/gateway/")});
    let (_, first) = config(&pool, service, 1, &settings, Some(key)).await;
    assert_eq!(
        probe(&pool, &cipher, &network, service).await.ok().unwrap(),
        json!({"applied":false,"status":"rejected"})
    );
    let rejected: String =
        sqlx::query_scalar("SELECT error_code FROM bot_config_applications WHERE id=$1")
            .bind(first)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rejected, "gateway_probe_failed");
    fixture.mode.store(1, Ordering::SeqCst);
    let (version, _) = config(&pool, service, 2, &settings, Some(key)).await;
    assert_eq!(
        probe(&pool, &cipher, &network, service).await.ok().unwrap(),
        json!({"applied":true,"status":"applied"})
    );
    assert_eq!(
        status_for(&pool, &cipher, &network, service)
            .await
            .ok()
            .unwrap()["state"],
        "online"
    );
    let saved: Uuid =
        sqlx::query_scalar("SELECT applied_config_version_id FROM bot_services WHERE id=$1")
            .bind(service)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(saved, version);
    let (_, obsolete) = config(&pool, service, 3, &settings, Some(key)).await;
    fixture.mode.store(2, Ordering::SeqCst);
    let probe_pool = pool.clone();
    let request = tokio::spawn(async move { probe(&probe_pool, &cipher, &network, service).await });
    tokio::time::timeout(Duration::from_secs(10), fixture.entered.notified())
        .await
        .unwrap();
    config(&pool, service, 4, &settings, Some(key)).await;
    fixture.release.notify_one();
    assert!(matches!(
        request.await.unwrap(),
        Err(Error::Conflict("gateway_candidate_changed", _))
    ));
    let pending: String =
        sqlx::query_scalar("SELECT status FROM bot_config_applications WHERE id=$1")
            .bind(obsolete)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending, "pending");
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE target_id=$1 AND action='bot.gateway.probed' AND owner_module='information'")
        .bind(service).fetch_one(&pool).await.unwrap();
    assert_eq!(count, 2);
    server.abort();
}
