use chrono::TimeDelta;

use super::*;

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn review_reads_paginate_metadata_and_enforce_body_retention_without_cleanup() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone());
    let cookie = login(&app).await;
    let service = Uuid::new_v4();
    sqlx::query("INSERT INTO bot_services (id,kind,name,enabled,row_version) VALUES ($1,'discord_bridge',$1::uuid::text,true,1)")
        .bind(service).execute(&pool).await.unwrap();
    let [
        pending,
        expired_pending,
        final_rejected,
        erased_summary,
        erased_body,
        decryption_key_missing,
        deleted,
    ] = std::array::from_fn(|_| Uuid::new_v4());
    let now = Utc::now();
    let legacy_at = now - TimeDelta::hours(3);
    let document =
        json!({"original":"fixture original","text":"fixture review text","matches":["fixture"]});
    let cipher = SecretCipher::new(CIPHER_KEY).unwrap();
    let body = cipher.encrypt(&document.to_string());
    for (id, state, pending_at, finalized, ciphertext, key, deleted_at) in [
        (
            pending,
            "pending",
            Some(now - TimeDelta::hours(2)),
            None,
            Some(body.as_str()),
            Some(cipher.key_id.as_str()),
            None,
        ),
        (
            expired_pending,
            "pending",
            Some(now - TimeDelta::days(8)),
            None,
            Some("unreadable"),
            Some("wrong-key"),
            None,
        ),
        (
            final_rejected,
            "rejected",
            Some(now - TimeDelta::days(2)),
            Some(now - TimeDelta::days(1)),
            Some(body.as_str()),
            Some(cipher.key_id.as_str()),
            None,
        ),
        (
            erased_summary,
            "completed",
            None,
            Some(now - TimeDelta::days(31)),
            Some("unreadable"),
            Some("wrong-key"),
            None,
        ),
        (erased_body, "expired", None, Some(now), None, None, None),
        (
            decryption_key_missing,
            "hold",
            None,
            None,
            Some(body.as_str()),
            Some(""),
            None,
        ),
        (deleted, "rejected", None, Some(now), None, None, Some(now)),
    ] {
        sqlx::query("INSERT INTO information_message_reviews (id,service_id,message_id,source_digest,state,body_cipher,key_id,
            received_at,checked_at,pending_at,finalized_at,deleted_at,row_version)
            VALUES ($1,$2,$3,repeat('a',64),$4,$5,$6,$7,$7,$8,$9,$10,3)")
            .bind(id).bind(service).bind(id.simple().to_string()).bind(state).bind(ciphertext).bind(key)
            .bind(legacy_at).bind(pending_at).bind(finalized).bind(deleted_at).execute(&pool).await.unwrap();
    }
    let base = "/api/v1/notifications/reviews";
    let (status, anon) = get(&app, &format!("{base}/{pending}"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(anon["code"], "admin_login_required");
    let mut order = [pending, expired_pending];
    order.sort_unstable_by(|a, b| b.cmp(a));
    let ceiling = page_cursor::time_token(now - TimeDelta::hours(2), Uuid::from_u128(u128::MAX));
    let (status, first) = get(
        &app,
        &format!("{base}?state=pending&limit=1&cursor={ceiling}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["items"][0]["id"], json!(order[0]));
    assert!(first["items"][0].get("body_cipher").is_none());
    assert!(first["items"][0].get("document").is_none());
    let token = first["next_cursor"].as_str().unwrap();
    assert_eq!(token, page_cursor::time_token(legacy_at, order[0]));
    let (_, next) = get(
        &app,
        &format!("{base}?state=pending&limit=1&cursor={token}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(next["items"][0]["id"], json!(order[1]));
    let (status, visible) = get(&app, &format!("{base}/{pending}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "{visible}");
    assert_eq!(visible["body_available"], true);
    assert_eq!(visible["document"], document);
    assert!(visible.get("key_id").is_none());
    assert!(visible.get("body_cipher").is_none());
    let (_, rejected) = get(&app, &format!("{base}/{final_rejected}"), Some(&cookie)).await;
    assert_eq!(rejected["failure_reason"], "manual_rejection");
    assert_eq!(rejected["document"], document);
    for expired in [expired_pending, erased_summary] {
        let (status, body) = get(&app, &format!("{base}/{expired}"), Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["body_available"], false);
        assert!(body.get("document").is_none());
    }
    let (status, body) = get(&app, &format!("{base}/{erased_body}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["body_available"], false);
    assert_eq!(body.get("document"), Some(&Value::Null));
    let (status, body) = get(
        &app,
        &format!("{base}/{decryption_key_missing}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body["code"], "review_body_deleted");
    let (status, body) = get(&app, &format!("{base}/{deleted}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "review_not_found");
    for path in [
        format!("{base}?limit=51"),
        format!("{base}?cursor={}", "a".repeat(513)),
        format!("{base}?state=obsolete"),
    ] {
        assert_eq!(
            get(&app, &path, Some(&cookie)).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn review_approval_queues_atomically_and_batch_actions_retain_only_allowed_data() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone());
    let cookie = login(&app).await;
    let [
        service,
        channel,
        approve,
        reject,
        obsolete,
        expired,
        bad,
        missing,
    ] = std::array::from_fn(|_| Uuid::new_v4());
    sqlx::query("INSERT INTO bot_services(id,kind,name,enabled,row_version) VALUES($1,'discord_bridge',$1::uuid::text,true,1)")
        .bind(service).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO notification_channels(id,kind,name,enabled,settings,row_version) VALUES($1,'smtp',$1::uuid::text,true,'{}',1)")
        .bind(channel).execute(&pool).await.unwrap();
    let cipher = SecretCipher::new(CIPHER_KEY).unwrap();
    let now = Utc::now();
    let original = json!({"original":"fixture message original","text":"fixture message original","matches":["match"],
        "source_message_ids":["12345678901234567"],"direct_action":{"channel_id":channel,"kind":"smtp","target":"fixture@example.test"}});
    let mut old = original.clone();
    old.as_object_mut().unwrap().remove("direct_action");
    let mut invalid = original.clone();
    invalid["direct_action"]["channel_id"] = json!(Uuid::new_v4());
    for (id, document, pending) in [
        (approve, &original, now),
        (reject, &original, now),
        (obsolete, &old, now),
        (expired, &original, now - TimeDelta::days(8)),
        (bad, &invalid, now),
    ] {
        let ciphertext = cipher.encrypt(&document.to_string());
        sqlx::query("INSERT INTO information_message_reviews (id,service_id,message_id,source_digest,state,body_cipher,key_id,
            lexicon_commit,normalization_version,received_at,checked_at,pending_at,row_version)
            VALUES ($1,$2,$3,repeat('a',64),'pending',$4,$5,repeat('a',40),'fixture-v1',$6,$7,$6,1)")
            .bind(id).bind(service).bind(id.simple().to_string()).bind(ciphertext).bind(&cipher.key_id)
            .bind(pending).bind(now).execute(&pool).await.unwrap();
    }

    let base = "/api/v1/notifications/reviews";
    let path = format!("{base}/{approve}/approve");
    let edit = json!({"row_version":1,"text":"fixture edited text"});
    assert_eq!(
        post(&app, &path, &cookie, None, false, &edit).await.0,
        StatusCode::FORBIDDEN
    );
    let (a, b) = tokio::join!(
        post(&app, &path, &cookie, None, true, &edit),
        post(&app, &path, &cookie, None, true, &edit)
    );
    let (winner, replay) = if a.0 == StatusCode::OK {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(winner.0, StatusCode::OK, "{}", winner.1);
    assert_eq!(winner.1["state"], "approved");
    assert_eq!(winner.1["row_version"], 2);
    assert_eq!(replay.0, StatusCode::CONFLICT);
    assert_eq!(replay.1["code"], "review_not_approvable");
    let intent: Uuid = winner.1["intent_id"].as_str().unwrap().parse().unwrap();
    let rows:Vec<(Uuid,String,Value,Uuid,String,String)>=sqlx::query_as("SELECT i.source_event_id,i.notification_kind,i.payload,
        d.channel_id,d.target_key,d.status FROM notification_intents i JOIN notification_deliveries d ON d.intent_id=i.id WHERE i.id=$1")
        .bind(intent).fetch_all(&pool).await.unwrap();
    assert_eq!(
        rows,
        vec![(
            approve,
            "forward".to_owned(),
            json!({"review_id":approve}),
            channel,
            "fixture@example.test".to_owned(),
            "pending".to_owned()
        )]
    );
    let (_, detail) = get(&app, &format!("{base}/{approve}"), Some(&cookie)).await;
    assert_eq!(detail["document"]["text"], "fixture edited text");
    assert_eq!(detail["document"]["original"], original["original"]);
    for (id, code) in [
        (obsolete, "legacy_forward_retired"),
        (expired, "review_not_approvable"),
    ] {
        let (status, error) = post(
            &app,
            &format!("{base}/{id}/approve"),
            &cookie,
            None,
            true,
            &edit,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], code);
    }
    assert_eq!(
        post(
            &app,
            &format!("{base}/{bad}/approve"),
            &cookie,
            None,
            true,
            &edit
        )
        .await
        .0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let checkpoint:(String,i32,Option<Uuid>,i64)=sqlx::query_as("SELECT state,row_version,intent_id,
        (SELECT count(*) FROM notification_intents WHERE source_event_id=$1) FROM information_message_reviews WHERE id=$1")
        .bind(bad).fetch_one(&pool).await.unwrap();
    assert_eq!(checkpoint, ("pending".to_owned(), 1, None, 0));

    let batch_path = format!("{base}/batch");
    let (status, result) = post(
        &app,
        &batch_path,
        &cookie,
        None,
        true,
        &json!({"ids":[missing,reject,approve,reject,expired],"action":"reject"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        result,
        json!([{"id":missing,"accepted":false},{"id":reject,"accepted":true},{"id":approve,"accepted":false},{"id":expired,"accepted":false}])
    );
    let (_, detail) = get(&app, &format!("{base}/{reject}"), Some(&cookie)).await;
    assert_eq!(detail["failure_reason"], "manual_rejection");
    assert_eq!(detail["row_version"], 2);
    assert_eq!(
        detail["document"],
        json!({"original":original["original"],"text":original["text"]})
    );
    let (status, result) = post(
        &app,
        &batch_path,
        &cookie,
        None,
        true,
        &json!({"ids":[approve,reject,missing],"action":"delete"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        result,
        json!([{"id":approve,"accepted":false},{"id":reject,"accepted":true},{"id":missing,"accepted":false}])
    );
    assert_eq!(
        get(&app, &format!("{base}/{reject}"), Some(&cookie))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let erased:bool=sqlx::query_scalar("SELECT deleted_at IS NOT NULL AND body_cipher IS NULL AND key_id IS NULL
        AND lexicon_commit IS NULL AND normalization_version IS NULL AND pending_at IS NULL AND approved_at IS NULL
        AND finalized_at IS NULL AND intent_id IS NULL AND row_version=3 FROM information_message_reviews WHERE id=$1")
        .bind(reject).fetch_one(&pool).await.unwrap();
    assert!(erased);
    let audit:Vec<(String,Value)>=sqlx::query_as("SELECT action,details FROM audit_logs WHERE target_id=ANY($1) AND owner_module='information' ORDER BY action")
        .bind(&[approve,reject]).fetch_all(&pool).await.unwrap();
    assert_eq!(
        audit,
        vec![
            (
                "review.approved".to_owned(),
                json!({"state":"approved","row_version":2})
            ),
            (
                "review.delete".to_owned(),
                json!({"state":"rejected","row_version":3})
            ),
            (
                "review.reject".to_owned(),
                json!({"state":"rejected","row_version":2})
            )
        ]
    );
}
