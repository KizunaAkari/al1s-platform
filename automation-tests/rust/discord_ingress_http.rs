use std::{
    io::Write,
    process::{Command, Stdio},
};

use super::*;

const URL: &str = "/api/v1/bots/worker/rule-matches";
const GUILD: &str = "12345678901234567";
const CHANNEL: &str = "12345678901234568";

async fn submit(app: &Router, credential: Option<&str>, body: &Value) -> (StatusCode, Value) {
    let mut request = Request::post(URL).header(header::CONTENT_TYPE, "application/json");
    if let Some(credential) = credential {
        request = request.header(header::AUTHORIZATION, credential);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn python_keys(
    rule: Uuid,
    message: &str,
    actions: &[Uuid],
    body: &str,
) -> (Uuid, Vec<String>, String) {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let script = concat!(
        "import hashlib,hmac,json,sys,uuid\n",
        "p=json.loads(sys.stdin.buffer.read())\n",
        "id=uuid.uuid5(uuid.NAMESPACE_URL,'discord-rule:'+p['rule']+':'+p['message'])\n",
        "keys=[uuid.uuid5(uuid.NAMESPACE_URL,'discord-rule-action:'+str(id)+':'+a).hex for a in p['actions']]\n",
        "key=hashlib.sha256(b'al1s-secret-fingerprint-v1\\0'+p['key'].encode()).digest()\n",
        "print(json.dumps([str(id),keys,hmac.new(key,p['body'].encode(),hashlib.sha256).hexdigest()]))\n"
    );
    let mut child = Command::new(python)
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&serde_json::to_vec(&json!({"rule":rule,"message":message,"actions":actions,"key":CIPHER_KEY,"body":body})).unwrap()).unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn discord_matches_preserve_worker_scope_python_deduplication_and_review_hold() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let [
        service,
        bot,
        worker,
        smtp,
        qq,
        disabled,
        rule,
        empty,
        direct,
        moderated,
        unavailable,
    ] = std::array::from_fn(|_| Uuid::new_v4());
    sqlx::query(
        "INSERT INTO bot_services(id,kind,name,enabled,row_version) VALUES
        ($1,'discord_bridge',$1::uuid::text,true,1),($2,'onebot_gateway',$2::uuid::text,true,1)",
    )
    .bind(service)
    .bind(bot)
    .execute(&pool)
    .await
    .unwrap();
    let (secret, digest) = crate::credentials::new_secret().await.unwrap();
    sqlx::query("INSERT INTO bot_worker_identities(id,service_id,credential_digest,credential_version,enabled)
        VALUES($1,$2,$3,1,true)").bind(worker).bind(service).bind(digest).execute(&pool).await.unwrap();
    let credential = format!("Bearer {worker}.{secret}");
    sqlx::query("INSERT INTO notification_channels(id,kind,name,enabled,settings,bot_service_id,row_version) VALUES
        ($1,'smtp',$1::uuid::text,true,'{}',NULL,1),($2,'qq',$2::uuid::text,true,'{}',$4,1),
        ($3,'smtp',$3::uuid::text,false,'{}',NULL,1)").bind(smtp).bind(qq).bind(disabled).bind(bot).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO discord_forward_rules(id,bot_service_id,name,guild_id,channel_id,trigger_kind,trigger_text,enabled,row_version)
        VALUES ($1,$3,'fixture',$4,$5,'contains','fixture',true,3),($2,$3,'fixture empty',$4,$5,'contains','fixture',true,3)")
        .bind(rule).bind(empty).bind(service).bind(GUILD).bind(CHANNEL).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO discord_forward_actions(id,rule_id,channel_id,kind,target,review_policy,position) VALUES
        ($1,$4,$5,'smtp','fixture@example.test','none',1),($2,$4,$6,'qq_group','12345678','lexicon',2),
        ($3,$4,$7,'smtp','disabled@example.test','none',3)")
        .bind(direct).bind(moderated).bind(unavailable).bind(rule).bind(smtp).bind(qq).bind(disabled).execute(&pool).await.unwrap();
    let cipher = Arc::new(SecretCipher::new(CIPHER_KEY).unwrap());
    let app = crate::http::bot_rule_routes(pool.clone(), cipher.clone(), Default::default()).layer(
        Extension(RequestId("discord-ingress-fixture".parse().unwrap())),
    );
    let message = "12345678901234569";
    let body = "fixture forward 文本";
    let input = json!({"rule_id":rule,"rule_version":3,"guild_id":GUILD,"channel_id":CHANNEL,
        "message_ids":[message],"body":body});
    assert_eq!(submit(&app, None, &input).await.0, StatusCode::UNAUTHORIZED);
    let mut altered = input.clone();
    altered["rule_id"] = json!(empty);
    let (status, value) = submit(&app, Some(&credential), &altered).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(value["code"], "discord_rule_no_destination");
    altered["rule_id"] = json!(rule);
    altered["rule_version"] = json!(4);
    let (status, value) = submit(&app, Some(&credential), &altered).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(value["code"], "discord_rule_stale");
    altered["rule_version"] = json!(3);
    altered["message_ids"] = json!([message, message]);
    let (status, value) = submit(&app, Some(&credential), &altered).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(value["code"], "invalid_forward_source");
    altered["message_ids"] = json!([message]);
    altered["body"] = json!("测".repeat(170_667));
    let (status, value) = submit(&app, Some(&credential), &altered).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(value["code"], "invalid_forward_body");

    let (a, b) = tokio::join!(
        submit(&app, Some(&credential), &input),
        submit(&app, Some(&credential), &input)
    );
    let (first, retry) = if a.1["replayed"] == false {
        (a, b)
    } else {
        (b, a)
    };
    let (event, keys, expected_digest) = python_keys(rule, message, &[direct, moderated], body);
    assert_eq!(first.0, StatusCode::ACCEPTED, "{}", first.1);
    assert_eq!(
        first.1,
        json!({"id":event,"actions":2,"replayed":false,"state":"accepted"})
    );
    assert_eq!(
        retry,
        (
            StatusCode::ACCEPTED,
            json!({"id":event,"actions":2,"replayed":true,"state":"accepted"})
        )
    );
    let records: Vec<(Uuid, String, String, String, String, String, Option<Uuid>)> =
        sqlx::query_as(
            "SELECT id,message_id,state,source_digest,
        body_cipher,key_id,intent_id FROM information_message_reviews WHERE service_id=$1",
        )
        .bind(service)
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(records.len(), 2);
    for (index, key) in keys.iter().enumerate() {
        let (id, _, state, digest, encrypted, key_id, intent) =
            records.iter().find(|row| row.1 == *key).unwrap();
        assert_eq!(digest, &expected_digest);
        let doc: Value = serde_json::from_str(&cipher.decrypt(encrypted, key_id).unwrap()).unwrap();
        assert_eq!(doc["text"], body);
        assert_eq!(doc["source_message_ids"], json!([message]));
        if index == 0 {
            assert_eq!(state, "approved");
            let row:(Value,Uuid,String)=sqlx::query_as("SELECT i.payload,d.channel_id,d.target_key
                FROM notification_intents i JOIN notification_deliveries d ON d.intent_id=i.id WHERE i.id=$1")
                .bind(intent.unwrap()).fetch_one(&pool).await.unwrap();
            assert_eq!(
                row,
                (
                    json!({"review_id":id}),
                    smtp,
                    "fixture@example.test".to_owned()
                )
            );
        } else {
            assert_eq!(state, "hold");
            assert!(intent.is_none());
            assert_eq!(doc["direct_action"]["target"], "group:12345678");
        }
    }
    let mut review_update = pool.begin().await.unwrap();
    sqlx::query("UPDATE information_message_reviews SET checked_at=now() WHERE service_id=$1")
        .bind(service)
        .execute(&mut *review_update)
        .await
        .unwrap();
    let replay_while_review_locked = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        crate::notification::review::ingress::receive(
            &pool,
            &cipher,
            &Default::default(),
            service,
            serde_json::from_value(input.clone()).unwrap(),
        ),
    )
    .await;
    review_update.rollback().await.unwrap();
    let Ok(Ok(receipt)) = replay_while_review_locked else {
        panic!("replay must return a receipt while review maintenance holds the row lock");
    };
    assert_eq!(receipt, retry.1);
    altered["body"] = json!("modified fixture");
    let (status, body) = submit(&app, Some(&credential), &altered).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "source_content_conflict");
}
