use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use super::*;

const OLD_SECRET: &str = "fixture-notification-原始密钥";
const NEXT_SECRET: &str = "fixture-notification-轮换密钥";

fn smtp_settings() -> Value {
    json!({"host":"mail.example.test","port":587,"from_address":"noreply@example.test",
        "security":"starttls","timeout_seconds":15.5,"username":"fixture"})
}

fn python_cipher(payload: Value) -> Value {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let program = concat!(
        "import json,sys\n",
        "sys.path.insert(0,sys.argv[1])\n",
        "from al1s.secrets.security import FernetSecretCipher\n",
        "p=json.loads(sys.stdin.buffer.read()); c=FernetSecretCipher(p['key'])\n",
        "v=[c.key_id,c.encrypt(p['secret'])] if 'secret' in p else c.decrypt(p['token'],p['key_id'])\n",
        "print(json.dumps(v))\n"
    );
    let mut child = Command::new(python)
        .args(["-I", "-B", "-X", "utf8", "-c", program])
        .arg(backend)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&payload).unwrap())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

async fn secret_row(pool: &PgPool, channel: Uuid) -> (Uuid, String, String) {
    sqlx::query_as(
        "SELECT s.id,s.ciphertext,s.key_id FROM encrypted_secrets s
        JOIN notification_channels c ON c.secret_id=s.id WHERE c.id=$1",
    )
    .bind(channel)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn secret_count(pool: &PgPool, channel: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM encrypted_secrets WHERE purpose=$1")
        .bind(format!("notification_channel:{channel}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

fn no_secrets(value: &Value) {
    for key in ["secret", "secret_id", "ciphertext", "key_id"] {
        assert!(value.get(key).is_none());
    }
    let serialized = value.to_string();
    assert!(!serialized.contains(OLD_SECRET));
    assert!(!serialized.contains(NEXT_SECRET));
}

async fn delete(
    app: &Router,
    path: &str,
    cookie: &str,
    version: &str,
    csrf: bool,
) -> (StatusCode, Vec<u8>) {
    let mut request = Request::delete(path)
        .header(header::COOKIE, cookie)
        .header(header::IF_MATCH, version);
    if csrf {
        request = request.header("x-al1s-csrf", "1");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    (
        status,
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn notification_channel_lifecycle_preserves_replays_pending_states_and_referenced_secrets() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone());
    let cookie = login(&app).await;
    let base = "/api/v1/notifications/channels";
    let key = Uuid::new_v4().to_string();
    let id = enqueue::resource_id("notification-channel", &key);
    let path = format!("{base}/{id}");
    let requested = json!({"kind":"smtp","name":format!("  channel fixture {id}  "),"settings":smtp_settings(),"secret":OLD_SECRET});
    let (a, b) = tokio::join!(
        post(&app, base, &cookie, Some(&key), true, &requested),
        post(&app, base, &cookie, Some(&key), true, &requested)
    );
    assert_eq!(a.0, StatusCode::CREATED, "{}", a.1);
    assert_eq!(a, b);
    assert_eq!(a.1["channel_id"], json!(id));
    assert_eq!(a.1["name"], format!("channel fixture {id}"));
    assert_eq!(a.1["secret_configured"], true);
    no_secrets(&a.1);
    assert_eq!(secret_count(&pool, id).await, 1);
    let (original, token, key_id) = secret_row(&pool, id).await;
    assert_eq!(
        python_cipher(json!({"key":CIPHER_KEY,"token":token,"key_id":key_id})),
        json!(OLD_SECRET)
    );
    let mut mismatch = requested.clone();
    mismatch["secret"] = json!(NEXT_SECRET);
    let (status, error) = post(&app, base, &cookie, Some(&key), true, &mismatch).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "idempotency_key_conflict");
    assert_eq!(secret_count(&pool, id).await, 1);
    let other_key = Uuid::new_v4().to_string();
    let (status, error) = post(&app, base, &cookie, Some(&other_key), true, &requested).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "notification_channel_conflict");
    assert_eq!(
        secret_count(
            &pool,
            enqueue::resource_id("notification-channel", &other_key)
        )
        .await,
        0
    );

    let bot = Uuid::new_v4();
    sqlx::query("INSERT INTO bot_services (id,kind,name,enabled,row_version) VALUES ($1,'onebot_gateway',$1::uuid::text,true,1)")
        .bind(bot).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO bot_config_versions (id,service_id,version_no,settings,secret_id,config_hash)
        VALUES (gen_random_uuid(),$1,1,'{}',$2,repeat('a',64))",
    )
    .bind(bot)
    .bind(original)
    .execute(&pool)
    .await
    .unwrap();
    let route = json!({"notification_kind":"terminal_alert","channel_id":id,"targets":["owner@example.test"],"template_key":"terminal_alert.v1"});
    let (status, route) = post(
        &app,
        "/api/v1/notifications/routes",
        &cookie,
        Some(&key),
        true,
        &route,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let route_id: Uuid = route["route_id"].as_str().unwrap().parse().unwrap();
    let body = json!({"channel_id":id,"targets":["pending@example.test","processing@example.test"],"summary":"channel fixture"});
    let (status, queued) = post(
        &app,
        "/api/v1/notifications/tests",
        &cookie,
        Some(&key),
        true,
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let intent: Uuid = queued["intent_id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE notification_deliveries SET status='processing',locked_by='fixture',locked_until=now()+interval '1 day'
        WHERE intent_id=$1 AND target_key='processing@example.test'").bind(intent).execute(&pool).await.unwrap();

    let rotation = json!({"enabled":false,"secret_change":"set","secret":NEXT_SECRET});
    let (status, etag, rotated) = patch_resource(&app, &path, &cookie, r#"W/"1""#, &rotation).await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(etag.as_deref(), Some("\"2\""));
    assert_eq!(rotated["enabled"], false);
    assert_eq!(rotated["secret_configured"], true);
    no_secrets(&rotated);
    let (new_secret, token, key_id) = secret_row(&pool, id).await;
    assert_ne!(new_secret, original);
    assert_eq!(
        SecretCipher::new(CIPHER_KEY)
            .unwrap()
            .decrypt(&token, &key_id)
            .unwrap(),
        NEXT_SECRET
    );
    assert_eq!(secret_count(&pool, id).await, 2);
    let states: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM notification_deliveries WHERE intent_id=$1 ORDER BY target_key",
    )
    .bind(intent)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(states, ["cancelled", "processing"]);
    let (status, _, error) = patch_resource(&app, &path, &cookie, "1", &rotation).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "notification_version_conflict");
    let (status, _, cleared) =
        patch_resource(&app, &path, &cookie, "2", &json!({"secret_change":"clear"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared["secret_configured"], false);
    assert_eq!(secret_count(&pool, id).await, 1);
    let (status, _, enabled) = patch_resource(
        &app,
        &path,
        &cookie,
        "3",
        &json!({"enabled":true,"secret_change":"set","secret":NEXT_SECRET}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(enabled["row_version"], 4);
    let key = Uuid::new_v4().to_string();
    let (status, queued) = post(
        &app,
        "/api/v1/notifications/tests",
        &cookie,
        Some(&key),
        true,
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let new_pending: Uuid = queued["intent_id"].as_str().unwrap().parse().unwrap();

    assert_eq!(
        delete(&app, &path, &cookie, "4", false).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, body) = delete(&app, &path, &cookie, "4", true).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    assert_eq!(secret_count(&pool, id).await, 1);
    let saved_reference: Uuid = sqlx::query_scalar(
        "SELECT secret_id FROM bot_config_versions WHERE service_id=$1 AND version_no=1",
    )
    .bind(bot)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(saved_reference, original);
    let channel_row:(bool,bool,Option<Uuid>,i32)=sqlx::query_as("SELECT enabled,deleted_at IS NOT NULL,secret_id,row_version FROM notification_channels WHERE id=$1")
        .bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(channel_row, (false, true, None, 5));
    let route_row: (bool, bool, i32) = sqlx::query_as(
        "SELECT enabled,deleted_at IS NOT NULL,row_version FROM notification_routes WHERE id=$1",
    )
    .bind(route_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(route_row, (false, true, 2));
    let states: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM notification_deliveries WHERE intent_id=$1 ORDER BY target_key",
    )
    .bind(new_pending)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(states, ["cancelled", "cancelled"]);
    let events:Vec<(String,Value)>=sqlx::query_as("SELECT event_type,payload FROM outbox_events WHERE aggregate_id=$1 AND owner_module='information' ORDER BY occurred_at")
        .bind(id).fetch_all(&pool).await.unwrap();
    assert_eq!(events.len(), 5);
    assert_eq!(
        events[4],
        (
            "notification.channel.deleted.v1".to_owned(),
            json!({"channel_id":id,"deleted_routes":1,"cancelled_deliveries":2,"row_version":5})
        )
    );
    let audit: Vec<Value> = sqlx::query_scalar(
        "SELECT details FROM audit_logs WHERE target_id=$1 AND owner_module='information'",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audit.len(), 5);
    for record in audit {
        no_secrets(&record);
    }
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn notification_channels_read_python_secrets_and_enforce_bot_service_ownership() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone());
    let cookie = login(&app).await;
    let base = "/api/v1/notifications/channels";
    let key = Uuid::new_v4().to_string();
    let id = enqueue::resource_id("notification-channel", &key);
    let secret = Uuid::new_v4();
    let encrypted = python_cipher(json!({"key":CIPHER_KEY,"secret":OLD_SECRET}));
    sqlx::query("INSERT INTO encrypted_secrets (id,purpose,ciphertext,key_id,row_version) VALUES ($1,$2,$3,$4,1)")
        .bind(secret).bind(format!("notification_channel:{id}")).bind(encrypted[1].as_str().unwrap())
        .bind(encrypted[0].as_str().unwrap()).execute(&pool).await.unwrap();
    let name = format!("legacy fixture {id}");
    sqlx::query(
        "INSERT INTO notification_channels(id,kind,name,enabled,settings,secret_id,row_version)
        VALUES ($1,'smtp',$2,false,$3,$4,7)",
    )
    .bind(id)
    .bind(&name)
    .bind(smtp_settings())
    .bind(secret)
    .execute(&pool)
    .await
    .unwrap();
    let (status, replayed) = post(
        &app,
        base,
        &cookie,
        Some(&key),
        true,
        &json!({"kind":"smtp","name":name,
        "settings":smtp_settings(),"secret":OLD_SECRET}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{replayed}");
    assert_eq!(replayed["row_version"], 7);
    assert_eq!(replayed["enabled"], false);
    assert_eq!(secret_count(&pool, id).await, 1);
    no_secrets(&replayed);

    let [qq, discord, disabled] = std::array::from_fn(|_| Uuid::new_v4());
    sqlx::query(
        "INSERT INTO bot_services (id,kind,name,enabled,row_version) VALUES
        ($1,'onebot_gateway',$1::uuid::text,true,1),($2,'discord_bridge',$2::uuid::text,true,1),
        ($3,'onebot_gateway',$3::uuid::text,false,1)",
    )
    .bind(qq)
    .bind(discord)
    .bind(disabled)
    .execute(&pool)
    .await
    .unwrap();
    let key = Uuid::new_v4().to_string();
    let valid =
        json!({"kind":"qq","name":format!("qq fixture {qq}"),"settings":{},"bot_service_id":qq});
    for (binding, code) in [
        (None, "bot_service_binding_required"),
        (Some(discord), "invalid_bot_service_binding"),
        (Some(disabled), "invalid_bot_service_binding"),
    ] {
        let mut rejected = valid.clone();
        rejected["bot_service_id"] = json!(binding);
        let (status, error) = post(&app, base, &cookie, Some(&key), true, &rejected).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["code"], code);
    }
    let mut rejected = valid.clone();
    rejected["secret"] = json!("");
    let (status, error) = post(&app, base, &cookie, Some(&key), true, &rejected).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "bot_secret_owned_elsewhere");
    let (status, created) = post(&app, base, &cookie, Some(&key), true, &valid).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["bot_service_id"], json!(qq));
    let path = format!("{base}/{}", created["channel_id"].as_str().unwrap());
    let (status, _, error) = patch_resource(
        &app,
        &path,
        &cookie,
        "1",
        &json!({"secret_change":"set","secret":NEXT_SECRET}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "bot_secret_owned_elsewhere");
}
