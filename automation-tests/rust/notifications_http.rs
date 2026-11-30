use axum::{
    body::{Body, to_bytes},
    http::{Request, header},
};
use tower::ServiceExt;

use super::*;

const CIPHER_KEY: &str = "notification-cipher-fixture-key-at-least-32-bytes";

#[path = "notifications_channels_http.rs"]
mod channel_cases;

#[path = "notifications_reviews_http.rs"]
mod review_cases;

#[path = "discord_ingress_http.rs"]
mod discord_cases;

#[path = "discord_admin_http.rs"]
mod discord_admin_cases;

fn router(pool: PgPool) -> Router {
    let admin = Arc::new(AdminSessions::new(
        "notification-fixture-only",
        false,
        vec![],
    ));
    notification_routes(
        pool,
        admin.clone(),
        Arc::new(SecretCipher::new(CIPHER_KEY).unwrap()),
        Default::default(),
    )
    .merge(super::super::operations_routes(
        admin,
        std::path::PathBuf::new(),
    ))
    .layer(Extension(RequestId(
        "notification-fixture".parse().unwrap(),
    )))
}

async fn login(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/auth/login")
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"password":"notification-fixture-only"}"#))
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

async fn get(app: &Router, path: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let mut request = Request::get(path);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn post(
    app: &Router,
    path: &str,
    cookie: &str,
    key: Option<&str>,
    csrf: bool,
    value: &Value,
) -> (StatusCode, Value) {
    let mut request = Request::post(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        request = request.header("Idempotency-Key", key);
    }
    if csrf {
        request = request.header("x-al1s-csrf", "1");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(value.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[test]
fn resource_ids_match_the_legacy_notifications_namespace() {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let output=std::process::Command::new(python).args(["-c",
        "from uuid import NAMESPACE_URL, uuid5; print(uuid5(NAMESPACE_URL, 'https://al1s.local/notification-test/notification-fixture-key'))"])
        .output().unwrap();
    assert!(output.status.success());
    let legacy = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        enqueue::resource_id("notification-test", "notification-fixture-key").to_string(),
        legacy.trim()
    );
}

#[tokio::test]
async fn notification_reads_require_admin_and_validate_query_shape() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:9/component_test")
        .unwrap();
    let app = router(pool);
    let id = Uuid::new_v4();
    for path in [
        "channels".to_owned(),
        "routes".to_owned(),
        "deliveries".to_owned(),
        "lexicon".to_owned(),
        format!("deliveries/{id}"),
        format!("sources/{id}"),
    ] {
        let (status, error) = get(&app, &format!("/api/v1/notifications/{path}"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(error["code"], "admin_login_required");
    }
    let cookie = login(&app).await;
    let (status, error) = post(
        &app,
        "/api/v1/notifications/lexicon/update",
        &cookie,
        None,
        false,
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error["code"], "admin_csrf_rejected");
    let (status, error) = get(
        &app,
        "/api/v1/notifications/channels?cursor=wrong",
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_page_cursor");
    for invalid in [
        "deliveries?status=rejected",
        "channels?limit=101",
        "routes?notification_kind=other",
        "sources/no-id",
    ] {
        assert_eq!(
            get(
                &app,
                &format!("/api/v1/notifications/{invalid}"),
                Some(&cookie)
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn notifications_keep_legacy_pagination_redaction_and_delivery_summaries() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone());
    let cookie = login(&app).await;
    let [secret, route, filtered_route, retired_route] = std::array::from_fn(|_| Uuid::new_v4());
    let mut channels = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    channels.sort_unstable_by(|a, b| b.cmp(a));
    let [top, older, retired] = channels;
    let at: chrono::DateTime<chrono::Utc> = "2031-02-03T04:05:06.123456Z".parse().unwrap();
    let mut tx = pool.begin().await.unwrap();
    let cipher = crate::secret_cipher::SecretCipher::new(
        "notification-cipher-fixture-key-at-least-32-bytes",
    )
    .unwrap();
    sqlx::query("INSERT INTO encrypted_secrets (id,purpose,ciphertext,key_id,row_version) VALUES ($1,'fixture',$2,$3,1)")
        .bind(secret).bind(cipher.encrypt("fixture-private-smtp-secret")).bind(cipher.key_id).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO notification_channels (id,kind,name,enabled,settings,secret_id,row_version,created_at,updated_at,deleted_at)
        VALUES ($1,'smtp',$4,true,'{\"port\":587}',$5,1,$6,$6,NULL),($2,'smtp',$7,false,'{}',NULL,2,$6,$6,NULL),
        ($3,'smtp',$8,false,'{}',NULL,3,$6,$6,$6)")
        .bind(top).bind(older).bind(retired).bind(format!("fixture top {top}")).bind(secret).bind(at)
        .bind(format!("fixture older {older}")).bind(format!("retired channel {retired}")).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO notification_routes (id,notification_kind,channel_id,targets,template_key,enabled,row_version,created_at,updated_at,deleted_at)
        VALUES ($1,'script_failure',$4,'[\"owner@example.test\"]','script_failure.v1',true,1,$5,$5,NULL),
        ($2,'terminal_alert',$4,'[\"owner@example.test\"]','terminal_alert.v1',true,1,$5,$5,NULL),
        ($3,'script_failure',$4,'[\"retired@example.test\"]','old.v1',false,2,$5,$5,$5)")
        .bind(route).bind(filtered_route).bind(retired_route).bind(top).bind(at).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    let endpoint = "/api/v1/notifications";
    let (status, first) = get(&app, &format!("{endpoint}/channels?limit=1"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK);
    let item = &first["items"][0];
    assert_eq!(item["channel_id"], json!(top));
    assert_eq!(item["settings"], json!({"port":587}));
    assert_eq!(item["secret_configured"], true);
    assert!(item.get("secret_id").is_none());
    assert!(item.get("ciphertext").is_none());
    let wire = first["next_cursor"].as_str().unwrap();
    let expected = page_cursor::time_token(at, top);
    assert_eq!(wire, expected);
    let (_, second) = get(
        &app,
        &format!("{endpoint}/channels?limit=1&cursor={expected}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(second["items"][0]["channel_id"], json!(older));
    let (_, next) = get(
        &app,
        &format!(
            "{endpoint}/channels?cursor={}",
            second["next_cursor"].as_str().unwrap()
        ),
        Some(&cookie),
    )
    .await;
    assert!(
        !next["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["channel_id"] == json!(retired))
    );
    let (status, routes) = get(
        &app,
        &format!("{endpoint}/routes?notification_kind=script_failure"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let routes = routes["items"].as_array().unwrap();
    assert!(
        routes.iter().any(|item| item["route_id"] == json!(route)
            && item["targets"] == json!(["owner@example.test"]))
    );
    assert!(!routes.iter().any(|item| {
        [filtered_route, retired_route]
            .iter()
            .any(|id| item["route_id"] == json!(id))
    }));

    let mut sent = Vec::new();
    for (disposition, outcomes, aggregate) in [
        ("no_route", &[][..], "no_route"),
        ("queued", &[][..], "inconsistent"),
        (
            "queued",
            &["pending", "processing", "sent"][..],
            "processing",
        ),
        ("queued", &["sent", "sent"][..], "sent"),
        ("queued", &["sent", "dead_letter"][..], "partial_failure"),
        ("queued", &["cancelled"][..], "cancelled"),
        ("queued", &["dead_letter", "cancelled"][..], "failed"),
    ] {
        let (event, intent, source) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        sqlx::query("INSERT INTO notification_intents (id,source_event_id,notification_kind,source_type,source_id,
          correlation_id,schema_version,payload,disposition,occurred_at) VALUES ($1,$2,'script_failure','execution',$3,$4,1,'{}',$5,$6)")
            .bind(intent).bind(event).bind(source).bind(event).bind(disposition).bind(at).execute(&pool).await.unwrap();
        let mut expected = std::collections::BTreeMap::new();
        for (index, outcome) in outcomes.iter().enumerate() {
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO notification_deliveries (id,intent_id,channel_id,channel_kind,targets,template_key,status,
              attempt_count,available_at,created_at,locked_by,locked_until,sent_at,dead_lettered_at,cancelled_at,row_version)
              VALUES ($1,$2,$3,'smtp',$4,'script_failure.v1',$5,1,$6,$6,
                CASE WHEN $5='processing' THEN 'fixture' END,CASE WHEN $5='processing' THEN $6 END,
                CASE WHEN $5='sent' THEN $6 END,CASE WHEN $5='dead_letter' THEN $6 END,
                CASE WHEN $5='cancelled' THEN $6 END,1)")
                .bind(id).bind(intent).bind(retired).bind(json!([format!("slot-{index}@example.test")]))
                .bind(outcome).bind(at).execute(&pool).await.unwrap();
            *expected.entry(*outcome).or_insert(0) += 1;
            if *outcome == "sent" {
                sent.push(id);
            }
        }
        let (status, body) = get(&app, &format!("{endpoint}/sources/{event}"), Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({"intent_id":intent,"source_event_id":event,"status":aggregate,"counts":expected})
        );
    }
    sent.sort_unstable_by(|a, b| b.cmp(a));
    let (status, page) = get(
        &app,
        &format!("{endpoint}/deliveries?status=sent&notification_kind=script_failure&limit=2"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"][0]["delivery_id"], json!(sent[0]));
    assert_eq!(page["items"][1]["delivery_id"], json!(sent[1]));
    let next = page["next_cursor"].as_str().unwrap();
    let (_,following)=get(&app,&format!("{endpoint}/deliveries?status=sent&notification_kind=script_failure&cursor={next}&limit=2"),Some(&cookie)).await;
    assert_eq!(following["items"][0]["delivery_id"], json!(sent[2]));

    sqlx::query("INSERT INTO notification_attempts (id,delivery_id,attempt_no,outcome,retryable,started_at,completed_at)
      SELECT gen_random_uuid(),$1,n,'failed',true,$2,$2 FROM generate_series(1,105) n")
        .bind(sent[0]).bind(at).execute(&pool).await.unwrap();
    let (status, body) = get(
        &app,
        &format!("{endpoint}/deliveries/{}", sent[0]),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["delivery"]["channel_name"],
        format!("retired channel {retired}")
    );
    assert_eq!(body["attempts"].as_array().unwrap().len(), 100);
    assert_eq!(body["attempts"][0]["attempt_no"], 1);
    assert_eq!(body["attempts"][99]["attempt_no"], 100);
    let (status, missing) = get(
        &app,
        &format!("{endpoint}/sources/{}", Uuid::new_v4()),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["code"], "notification_intent_not_found");
    let (status, missing) = get(
        &app,
        &format!("{endpoint}/deliveries/{}", Uuid::new_v4()),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing["code"], "notification_delivery_not_found");
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn notifications_enqueue_once_and_expand_each_target_without_sending() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone());
    let cookie = login(&app).await;
    let [enabled, disabled, rule, disabled_rule] = std::array::from_fn(|_| Uuid::new_v4());
    sqlx::query(
        "INSERT INTO notification_channels (id,kind,name,enabled,settings,row_version)
        VALUES ($1,'smtp',$1::uuid::text,true,'{}',1),($2,'smtp',$2::uuid::text,false,'{}',1)",
    )
    .bind(enabled)
    .bind(disabled)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO notification_routes (id,notification_kind,channel_id,targets,template_key,enabled,row_version)
        VALUES ($1,'conditional_skip',$3,$5,'conditional_skip.v1',true,1),
        ($2,'conditional_skip',$4,$6,'conditional_skip.v1',true,1)")
        .bind(rule).bind(disabled_rule).bind(enabled).bind(disabled)
        .bind(json!(["alpha@example.test","beta@example.test","alpha@example.test"]))
        .bind(json!(["disabled@example.test"])).execute(&pool).await.unwrap();

    let source = Uuid::new_v4();
    let event = Uuid::new_v4();
    let intent_path = "/api/v1/notifications/intents";
    let intent = json!({"source_event_id":event,"notification_kind":"conditional_skip","source_type":"execution",
        "source_id":source,"occurred_at":"2026-11-30T12:25:10.123456999+08:00","summary":"migration fixture"});
    assert_eq!(
        post(&app, intent_path, &cookie, None, false, &intent)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (first, replay) = tokio::join!(
        post(&app, intent_path, &cookie, None, true, &intent),
        post(&app, intent_path, &cookie, None, true, &intent)
    );
    assert_eq!(first.0, StatusCode::ACCEPTED, "{}", first.1);
    assert_eq!(first, replay);
    assert_eq!(first.1["disposition"], "queued");
    let intent_id: Uuid = first.1["intent_id"].as_str().unwrap().parse().unwrap();
    let queued: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT channel_id,target_key,status FROM notification_deliveries
        WHERE intent_id=$1 ORDER BY target_key",
    )
    .bind(intent_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        queued,
        vec![
            (
                enabled,
                "alpha@example.test".to_owned(),
                "pending".to_owned()
            ),
            (
                enabled,
                "beta@example.test".to_owned(),
                "pending".to_owned()
            )
        ]
    );
    let mut replaced = intent.clone();
    replaced["occurred_at"] = json!("2026-11-30T04:25:10.123456Z");
    assert_eq!(
        post(&app, intent_path, &cookie, None, true, &replaced).await,
        first
    );
    replaced["summary"] = json!("different");
    let (status, error) = post(&app, intent_path, &cookie, None, true, &replaced).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "notification_source_conflict");
    replaced["source_event_id"] = json!(Uuid::new_v4());
    replaced["notification_kind"] = json!("storage_low");
    let (status, unrouted) = post(&app, intent_path, &cookie, None, true, &replaced).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(unrouted["disposition"], "no_route");

    let test_path = "/api/v1/notifications/tests";
    let key = Uuid::new_v4().to_string();
    let input = json!({"channel_id":enabled,"targets":["  alpha@example.test ","beta@example.test","alpha@example.test"],"summary":" test message "});
    assert_eq!(
        post(&app, test_path, &cookie, None, true, &input).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (a, b) = tokio::join!(
        post(&app, test_path, &cookie, Some(&key), true, &input),
        post(&app, test_path, &cookie, Some(&key), true, &input)
    );
    assert_eq!(a.0, StatusCode::ACCEPTED, "{}", a.1);
    assert_eq!(b.0, StatusCode::ACCEPTED, "{}", b.1);
    assert_ne!(a.1["replayed"], b.1["replayed"]);
    assert_eq!(a.1["intent_id"], b.1["intent_id"]);
    assert_eq!(a.1["delivery_id"], b.1["delivery_id"]);
    let test_intent: Uuid = a.1["intent_id"].as_str().unwrap().parse().unwrap();
    let stored: (Uuid, Value) =
        sqlx::query_as("SELECT source_event_id,payload FROM notification_intents WHERE id=$1")
            .bind(test_intent)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        stored,
        (
            enqueue::resource_id("notification-test", &key),
            json!({"summary":"test message","targets":["alpha@example.test","beta@example.test"]})
        )
    );
    let delivery_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM notification_deliveries WHERE intent_id=$1 ORDER BY created_at,id",
    )
    .bind(test_intent)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(delivery_ids.len(), 2);
    assert_eq!(a.1["delivery_id"], json!(delivery_ids[0]));
    sqlx::query("UPDATE notification_channels SET enabled=false WHERE id=$1")
        .bind(enabled)
        .execute(&pool)
        .await
        .unwrap();
    let (status, replay) = post(&app, test_path, &cookie, Some(&key), true, &input).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["delivery_id"], a.1["delivery_id"]);
    let (status, error) = post(&app, test_path, &cookie, Some("new-test-key"), true, &input).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "notification_channel_disabled");
    let mut mismatching = input.clone();
    mismatching["summary"] = json!("another body");
    let (status, error) = post(&app, test_path, &cookie, Some(&key), true, &mismatching).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "idempotency_key_conflict");
}

async fn patch_resource(
    app: &Router,
    path: &str,
    cookie: &str,
    version: &str,
    body: &Value,
) -> (StatusCode, Option<String>, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::patch(path)
                .header(header::COOKIE, cookie)
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::IF_MATCH, version)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let etag = response
        .headers()
        .get(header::ETAG)
        .map(|value| value.to_str().unwrap().to_owned());
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, etag, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn notification_routes_keep_versions_and_cancel_only_pending_deliveries() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone());
    let cookie = login(&app).await;
    let channel = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO notification_channels (id,kind,name,enabled,settings,row_version)
        VALUES ($1,'smtp',$1::uuid::text,true,'{}',1)",
    )
    .bind(channel)
    .execute(&pool)
    .await
    .unwrap();
    let base = "/api/v1/notifications/routes";
    let key = Uuid::new_v4().to_string();
    let create = json!({"notification_kind":"script_failure","channel_id":channel,
        "targets":[" owner@example.test ","other@example.test","owner@example.test"],"template_key":"script_failure.v1"});
    let (status, route) = post(&app, base, &cookie, Some(&key), true, &create).await;
    assert_eq!(status, StatusCode::CREATED, "{route}");
    assert_eq!(
        route["targets"],
        json!(["owner@example.test", "other@example.test"])
    );
    assert_eq!(route["row_version"], 1);
    let route_id = enqueue::resource_id("notification-route", &key);
    assert_eq!(route["route_id"], json!(route_id));
    assert_eq!(
        post(&app, base, &cookie, Some(&key), true, &create).await,
        (status, route)
    );
    let (status, error) = post(
        &app,
        base,
        &cookie,
        Some("notification-route-duplicate-fixture"),
        true,
        &create,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "notification_route_conflict");
    let mut wrong_kind = create.clone();
    wrong_kind["notification_kind"] = json!("conditional_skip");
    let (status, error) = post(
        &app,
        base,
        &cookie,
        Some("notification-route-kind-fixture"),
        true,
        &wrong_kind,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "notification_route_channel_forbidden");
    wrong_kind["notification_kind"] = json!("forward");
    let (status, error) = post(
        &app,
        base,
        &cookie,
        Some("notification-route-kind-fixture"),
        true,
        &wrong_kind,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "legacy_forward_retired");

    let event = json!({"source_event_id":Uuid::new_v4(),"notification_kind":"script_failure","source_type":"execution",
        "source_id":Uuid::new_v4(),"occurred_at":"2026-11-30T04:25:10Z","summary":"route fixture"});
    let (status, intent) = post(
        &app,
        "/api/v1/notifications/intents",
        &cookie,
        None,
        true,
        &event,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{intent}");
    let intent: Uuid = intent["intent_id"].as_str().unwrap().parse().unwrap();
    let processing=sqlx::query("UPDATE notification_deliveries SET status='processing',locked_by='fixture',locked_until=now()+interval '1 day'
        WHERE intent_id=$1 AND route_id=$2 AND target_key='other@example.test'").bind(intent).bind(route_id).execute(&pool).await.unwrap();
    assert_eq!(processing.rows_affected(), 1);
    let endpoint = format!("{base}/{route_id}");
    let patch = json!({"enabled":false,"template_key":"  script_failure.v1  "});
    let (first, second) = tokio::join!(
        patch_resource(&app, &endpoint, &cookie, r#"W/"1""#, &patch),
        patch_resource(&app, &endpoint, &cookie, "1", &patch)
    );
    let (winner, stale) = if first.0 == StatusCode::OK {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(winner.0, StatusCode::OK, "{}", winner.2);
    assert_eq!(winner.1.as_deref(), Some("\"2\""));
    assert_eq!(winner.2["template_key"], "script_failure.v1");
    assert_eq!(winner.2["enabled"], false);
    assert_eq!(stale.0, StatusCode::CONFLICT);
    assert_eq!(stale.2["code"], "notification_version_conflict");
    assert_eq!(
        stale.2["message"],
        "Expected row version 1, but current version is 2"
    );
    let statuses: Vec<(String, String)> = sqlx::query_as(
        "SELECT target_key,status FROM notification_deliveries
        WHERE intent_id=$1 AND route_id=$2 ORDER BY target_key",
    )
    .bind(intent)
    .bind(route_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        statuses,
        vec![
            ("other@example.test".to_owned(), "processing".to_owned()),
            ("owner@example.test".to_owned(), "cancelled".to_owned())
        ]
    );
    let audit: Vec<(String,Value)>=sqlx::query_as("SELECT action,details FROM audit_logs WHERE target_id=$1 AND owner_module='information' ORDER BY action")
        .bind(route_id).fetch_all(&pool).await.unwrap();
    assert_eq!(audit.len(), 2);
    assert_eq!(
        audit[1],
        (
            "notification.route.updated".to_owned(),
            json!({"route_id":route_id,"enabled":false,"cancelled_deliveries":1,"row_version":2})
        )
    );
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox_events WHERE aggregate_id=$1 AND owner_module='information'",
    )
    .bind(route_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(events, 2);
}
