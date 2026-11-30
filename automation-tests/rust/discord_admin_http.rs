use super::*;

const BASE: &str = "/api/v1/notifications/discord-forward-rules";

async fn modify(
    app: &Router,
    method: Method,
    path: &str,
    cookie: &str,
    expected: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, cookie)
                .header(header::IF_MATCH, expected)
                .header("x-al1s-csrf", "1")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (
        status,
        if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        },
    )
}

use axum::http::Method;

async fn services(pool: &PgPool) -> (Uuid, Uuid, Uuid, Uuid, Uuid) {
    let [discord, other, qq_bot, smtp, qq] = std::array::from_fn(|_| Uuid::new_v4());
    sqlx::query(
        "INSERT INTO bot_services(id,kind,name,enabled,row_version) VALUES
        ($1,'discord_bridge',$1::uuid::text,true,1),($2,'discord_bridge',$2::uuid::text,true,1),
        ($3,'onebot_gateway',$3::uuid::text,true,1)",
    )
    .bind(discord)
    .bind(other)
    .bind(qq_bot)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO notification_channels(id,kind,name,enabled,settings,bot_service_id,row_version) VALUES
        ($1,'smtp',$1::uuid::text,true,'{}',NULL,1),($2,'qq',$2::uuid::text,true,'{}',$3,1)")
        .bind(smtp).bind(qq).bind(qq_bot).execute(pool).await.unwrap();
    (discord, other, qq_bot, smtp, qq)
}

fn rule(service: Uuid, smtp: Uuid, qq: Uuid) -> Value {
    json!({"bot_service_id":service,"name":" fixture admin rule ","guild_id":"12345678901234567",
        "channel_id":"12345678901234568","trigger_kind":"contains","trigger_text":" fixture ",
        "actions":[{"channel_id":smtp,"kind":"smtp","target":"fixture@example.test","review_policy":"none"},
                   {"channel_id":qq,"kind":"qq_group","target":"12345678","review_policy":"lexicon"}]})
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn administrator_rules_preserve_policy_pagination_replacement_and_worker_versions() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone());
    let cookie = login(&app).await;
    let (service, other, qq_bot, smtp, qq) = services(&pool).await;
    let original = rule(service, smtp, qq);
    assert_eq!(
        post(&app, BASE, &cookie, None, false, &original).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&app, &format!("{BASE}?bot_service_id={service}"), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let mut invalid = original.clone();
    invalid["actions"][1]["review_policy"] = json!("none");
    let (status, error) = post(&app, BASE, &cookie, None, true, &invalid).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_action_policy");
    invalid = original.clone();
    invalid["actions"][0]["channel_id"] = json!(qq);
    let (status, error) = post(&app, BASE, &cookie, None, true, &invalid).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_action_channel");
    invalid = original.clone();
    invalid["actions"][0]["target"] = json!("invalid address");
    let (status, error) = post(&app, BASE, &cookie, None, true, &invalid).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_action_target");
    invalid = original.clone();
    invalid["trigger_kind"] = json!("frequency");
    let (status, error) = post(&app, BASE, &cookie, None, true, &invalid).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_frequency");
    invalid = original.clone();
    invalid["bot_service_id"] = json!(qq_bot);
    let (status, error) = post(&app, BASE, &cookie, None, true, &invalid).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "discord_bot_not_found");

    let (status, first) = post(&app, BASE, &cookie, None, true, &original).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["name"], "fixture admin rule");
    assert_eq!(first["trigger_text"], " fixture ");
    assert_eq!(first["actions"][0]["kind"], "smtp");
    assert_eq!(first["actions"][1]["kind"], "qq_group");
    assert_eq!(first["row_version"], 1);
    assert!(first["actions"][0].get("position").is_none());
    let first_id: Uuid = first["id"].as_str().unwrap().parse().unwrap();
    let (status, second) = post(&app, BASE, &cookie, None, true, &original).await;
    assert_eq!(status, StatusCode::CREATED);
    let second_id: Uuid = second["id"].as_str().unwrap().parse().unwrap();
    let mut elsewhere = original.clone();
    elsewhere["bot_service_id"] = json!(other);
    assert_eq!(
        post(&app, BASE, &cookie, None, true, &elsewhere).await.0,
        StatusCode::CREATED
    );
    let (status, page) = get(
        &app,
        &format!("{BASE}?bot_service_id={service}&limit=1"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"][0]["id"], json!(first_id.min(second_id)));
    assert_eq!(page["next_cursor"], page["items"][0]["id"]);
    let (_, page) = get(
        &app,
        &format!(
            "{BASE}?bot_service_id={service}&limit=1&after_id={}",
            first_id.min(second_id)
        ),
        Some(&cookie),
    )
    .await;
    assert_eq!(page["items"][0]["id"], json!(first_id.max(second_id)));

    let worker = Uuid::new_v4();
    let (secret, digest) = crate::credentials::new_secret().await.unwrap();
    sqlx::query("INSERT INTO bot_worker_identities(id,service_id,credential_digest,credential_version,enabled)
        VALUES($1,$2,$3,1,true)").bind(worker).bind(service).bind(digest).execute(&pool).await.unwrap();
    let credential = format!("Bearer {worker}.{secret}");
    let worker_api = crate::http::bot_rule_routes(
        pool.clone(),
        Arc::new(SecretCipher::new(CIPHER_KEY).unwrap()),
        Default::default(),
    )
    .layer(Extension(RequestId(
        "forward-rule-worker-fixture".parse().unwrap(),
    )));
    let source = json!({"rule_id":first_id,"rule_version":1,"guild_id":original["guild_id"],"channel_id":original["channel_id"],
        "message_ids":["12345678901234569"],"body":"fixture"});
    let endpoint = format!("{BASE}/{first_id}");
    let (status, error) = modify(&app, Method::PUT, &endpoint, &cookie, "1", &elsewhere).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "discord_rule_not_found");
    let mut edited = original.clone();
    edited["trigger_kind"] = json!("frequency");
    edited["trigger_text"] = Value::Null;
    edited["frequency_count"] = json!(3);
    edited["frequency_window_seconds"] = json!(60);
    edited["cooldown_seconds"] = json!(30);
    edited["actions"].as_array_mut().unwrap().reverse();
    let (a, b) = tokio::join!(
        modify(&app, Method::PUT, &endpoint, &cookie, "1", &edited),
        modify(&app, Method::PUT, &endpoint, &cookie, "1", &edited)
    );
    let (winner, stale) = if a.0 == StatusCode::OK {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(winner.0, StatusCode::OK, "{}", winner.1);
    assert_eq!(winner.1["created_at"], first["created_at"]);
    assert_eq!(winner.1["row_version"], 2);
    assert_eq!(winner.1["actions"][0]["kind"], "qq_group");
    assert_ne!(winner.1["actions"][0]["id"], first["actions"][1]["id"]);
    assert_eq!(stale.0, StatusCode::CONFLICT);
    assert_eq!(stale.1["code"], "discord_rule_conflict");
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM discord_forward_actions WHERE rule_id=$1")
            .bind(first_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 2);
    let (status, error) = hit(&worker_api, &credential, &source).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "discord_rule_stale");
    let response = worker_api
        .clone()
        .oneshot(
            Request::get("/api/v1/bots/worker/forward-rules")
                .header(header::AUTHORIZATION, &credential)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let feed: Value = serde_json::from_slice(&bytes).unwrap();
    let row = feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(first_id))
        .unwrap();
    assert_eq!(row["row_version"], 2);
    assert_eq!(row["actions"], json!([]));
    assert_eq!(
        modify(&app, Method::DELETE, &endpoint, &cookie, "1", &Value::Null)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        modify(&app, Method::DELETE, &endpoint, &cookie, "2", &Value::Null)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let (_, page) = get(
        &app,
        &format!("{BASE}?bot_service_id={service}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["id"], json!(second_id));
}

async fn hit(app: &Router, credential: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/bots/worker/rule-matches")
                .header(header::AUTHORIZATION, credential)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn simultaneous_rule_creates_cannot_exceed_the_enabled_limit() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone());
    let cookie = login(&app).await;
    let (service, _, _, smtp, qq) = services(&pool).await;
    sqlx::query("INSERT INTO discord_forward_rules(id,bot_service_id,name,guild_id,channel_id,trigger_kind,trigger_text,enabled,row_version)
        SELECT gen_random_uuid(),$1,'fixture','12345678901234567','12345678901234568','contains','fixture',n<=499,1
        FROM generate_series(1,5000) n").bind(service).execute(&pool).await.unwrap();
    let original = rule(service, smtp, qq);
    let (a, b) = tokio::join!(
        post(&app, BASE, &cookie, None, true, &original),
        post(&app, BASE, &cookie, None, true, &original)
    );
    let (winner, refused) = if a.0 == StatusCode::CREATED {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(winner.0, StatusCode::CREATED, "{}", winner.1);
    assert_eq!(refused.0, StatusCode::CONFLICT);
    assert_eq!(refused.1["code"], "discord_rule_limit");
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM discord_forward_rules WHERE bot_service_id=$1 AND enabled",
    )
    .bind(service)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 500);
    let (status, page) = get(
        &app,
        &format!("{BASE}?bot_service_id={service}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"].as_array().unwrap().len(), 50);
    assert_eq!(page["next_cursor"], page["items"][49]["id"]);
}
