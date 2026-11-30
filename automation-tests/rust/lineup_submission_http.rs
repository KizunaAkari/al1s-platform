use std::{
    io::Write,
    process::{Command, Stdio},
};

use chrono::Utc;
use tokio::sync::{mpsc, watch};

use super::*;

async fn post(
    app: &Router,
    endpoint: &str,
    cookie: &str,
    csrf: bool,
    body: &Value,
) -> (StatusCode, Value) {
    let mut request = Request::post(endpoint)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json");
    if csrf {
        request = request.header("x-al1s-csrf", "1");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    (response.status(), json_body(response).await)
}

fn legacy_hash(payload: &Value, compact: bool) -> String {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut command=Command::new(python).args(["-c",concat!("import hashlib,json,sys; data=json.loads(sys.stdin.buffer.read()); ",
        "opts=dict(sort_keys=True); opts.update(separators=(',', ':'),ensure_ascii=False) if sys.argv[1]=='compact' else None; ",
        "print(hashlib.sha256(json.dumps(data,**opts).encode('utf-8')).hexdigest())"),if compact { "compact" } else { "receipt" }])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    command
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(payload).unwrap())
        .unwrap();
    let output = command.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn seed(pool: &PgPool, version: &str, records: &[Uuid]) -> (Uuid, Uuid) {
    let terminal = Uuid::new_v4();
    let profile = Uuid::new_v4();
    let blobs: Vec<_> = records.iter().map(|_| Uuid::new_v4()).collect();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO terminals (id,installation_id,terminal_type,display_name,agent_version,service_status,acceptance_status,row_version)
        VALUES ($1,gen_random_uuid(),'linux','lineup submit fixture','fixture','online','accepting',1)")
        .bind(terminal).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO terminal_capability_profiles (id,terminal_id,revision,schema_version,protocol_version,agent_version,
        os_name,os_version,architecture,cpu_cores,memory_bytes,storage_available_bytes,low_resource,provider_keys,details,manifest_hash)
        VALUES ($1,$2,1,1,1,'fixture','linux','fixture','x86_64',4,2147483648,2147483648,false,$3,'{}',repeat('a',64))")
        .bind(profile).bind(terminal).bind(json!([lineup::CAPABILITY])).execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE terminals SET current_capability_profile_id=$2 WHERE id=$1")
        .bind(terminal)
        .bind(profile)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,ready_at,row_version)
        SELECT id,repeat(replace(id::text,'-',''),2),1,'image/png','lineup/'||id::text||'.png','ready',now(),1
        FROM unnest($1::uuid[]) AS b(id)")
        .bind(&blobs).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO lineup_recognitions (id,blob_id,name,width,height,catalog_version,created_at,row_version)
        SELECT id,blob,id::text,16,8,$3,now(),1 FROM unnest($1::uuid[],$2::uuid[]) AS r(id,blob)")
        .bind(records).bind(&blobs).bind(version).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    (terminal, blobs[0])
}

async fn first_package(pool: &PgPool, task: Uuid) -> (Uuid, Value) {
    let (_ready_tx, ready) = watch::channel(true);
    let (stop_tx, stop) = watch::channel(false);
    let (logs, _receive) = mpsc::channel(16);
    let worker = tokio::spawn(crate::scheduler::run(
        pool.clone(),
        Duration::from_millis(40),
        ready,
        stop,
        logs,
    ));
    let package=tokio::time::timeout(Duration::from_secs(12),async {
        loop {
            let loaded: Option<(Uuid,Value)>=sqlx::query_as("SELECT e.id,p.manifest FROM executions e
               JOIN plan_occurrences o ON o.id=e.occurrence_id JOIN task_packages p ON p.execution_id=e.id
               WHERE e.task_request_id=$1 AND o.ordinal=1")
                .bind(task).fetch_optional(pool).await.unwrap();
            if let Some(package)=loaded { break package; }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }).await;
    stop_tx.send(true).unwrap();
    worker.await.unwrap();
    package.expect("scheduler should create the first Lineup package")
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn batch_submission_replays_legacy_receipts_dispatches_in_order_and_coalesces_retry() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let version = source_catalog()["version"].as_str().unwrap().to_owned();
    let [two, one, stale] = std::array::from_fn(|_| Uuid::new_v4());
    let ordered = [one, two];
    let (terminal, blob) = seed(&pool, &version, &[one, two, stale]).await;
    sqlx::query("UPDATE lineup_recognitions SET catalog_version='outdated' WHERE id=$1")
        .bind(stale)
        .execute(&pool)
        .await
        .unwrap();
    let app = router(pool.clone(), fixture_storage("http://127.0.0.1:1"));
    let cookie = cookie(&app).await;
    let base = "/api/v1/lineup/tasks";
    let key = Uuid::new_v4();
    let input = json!({"record_ids":ordered,"idempotency_key":key,"terminal_id":terminal,
        "layout_hint":"left_attack","recognition_mode":"portrait"});
    assert_eq!(
        post(&app, base, &cookie, false, &input).await.0,
        StatusCode::FORBIDDEN
    );
    let mut rejected = input.clone();
    rejected["record_ids"] = json!([one, one]);
    let (status, body) = post(&app, base, &cookie, true, &rejected).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "lineup_batch_size");
    rejected["record_ids"] = json!([stale]);
    let (status, body) = post(&app, base, &cookie, true, &rejected).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "lineup_catalog_changed");
    let (first, second) = tokio::join!(
        post(&app, base, &cookie, true, &input),
        post(&app, base, &cookie, true, &input)
    );
    assert_eq!(first.0, StatusCode::CREATED, "{}", first.1);
    assert_eq!(first, second);
    let task: Uuid = first.1["task_id"].as_str().unwrap().parse().unwrap();
    let legacy_payload = json!({"ids":ordered,"retry":"None","terminal":terminal,
        "options":{"layout_hint":"left_attack","recognition_mode":"portrait"}});
    let hash = legacy_hash(&legacy_payload, false);
    let stored: (String, Uuid) =
        sqlx::query_as("SELECT request_hash,task_id FROM lineup_submission_receipts WHERE key=$1")
            .bind(format!("lineup-batch:{key}"))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, (hash.clone(), task));
    let actual: Vec<(Uuid, i32, i32)> = sqlx::query_as(
        "SELECT r.id,o.ordinal,r.row_version FROM lineup_recognitions r
        JOIN plan_occurrences o ON o.id=r.occurrence_id WHERE r.task_id=$1 ORDER BY o.ordinal",
    )
    .bind(task)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(actual, vec![(one, 1, 2), (two, 2, 2)]);
    let event: (String,Value)=sqlx::query_as("SELECT a.summary,o.payload FROM audit_logs a JOIN outbox_events o ON o.correlation_id=a.correlation_id
        AND o.aggregate_id=a.target_id WHERE a.target_id=$1 AND o.event_type='execution.task_created.v1'")
        .bind(task).fetch_one(&pool).await.unwrap();
    assert_eq!(
        event,
        (
            "lineup_batch_created".to_owned(),
            json!({"task_id":task,"task_type":"batch","occurrence_count":2})
        )
    );
    let different = json!({"record_ids":[two,one],"idempotency_key":key,"terminal_id":terminal,
        "layout_hint":"left_attack","recognition_mode":"portrait"});
    let (status, body) = post(&app, base, &cookie, true, &different).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "idempotency_key_reused");

    let legacy_key = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO lineup_submission_receipts (key,request_hash,task_id) VALUES ($1,$2,$3)",
    )
    .bind(format!("lineup-batch:{legacy_key}"))
    .bind(hash)
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE terminals SET service_status='offline' WHERE id=$1")
        .bind(terminal)
        .execute(&pool)
        .await
        .unwrap();
    let mut inherited = input.clone();
    inherited["idempotency_key"] = json!(legacy_key);
    assert_eq!(post(&app, base, &cookie, true, &inherited).await, first);
    sqlx::query("UPDATE terminals SET service_status='online' WHERE id=$1")
        .bind(terminal)
        .execute(&pool)
        .await
        .unwrap();

    let retry_path = format!("{base}/{task}/retry");
    let retry_key = Uuid::new_v4();
    let retry = json!({"idempotency_key":retry_key});
    let (status, body) = post(&app, &retry_path, &cookie, true, &retry).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "lineup_task_active");
    let (execution, package) = first_package(&pool, task).await;
    assert_eq!(package["source"]["module"], "lineup_batch");
    assert_eq!(package["resources"][0]["blob_id"], json!(blob));
    assert_eq!(package["manifest"]["layout_hint"], "left_attack");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM executions WHERE task_request_id=$1")
        .bind(task)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    sqlx::query("UPDATE executions SET status='timed_out',ended_at=now() WHERE id=$1")
        .bind(execution)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE execution_attempts SET status='timed_out',ended_at=now() WHERE execution_id=$1",
    )
    .bind(execution)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE plan_occurrences SET status='cancelled' WHERE task_request_id=$1 AND ordinal=2",
    )
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE task_requests SET lifecycle_status='completed',completed_at=now() WHERE id=$1",
    )
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    let other_key = Uuid::new_v4();
    let other = json!({"idempotency_key":other_key});
    let (first_retry, coalesced) = tokio::join!(
        post(&app, &retry_path, &cookie, true, &retry),
        post(&app, &retry_path, &cookie, true, &other)
    );
    assert_eq!(first_retry.0, StatusCode::CREATED, "{}", first_retry.1);
    assert_eq!(first_retry, coalesced);
    let child: Uuid = first_retry.1["task_id"].as_str().unwrap().parse().unwrap();
    let clone: Vec<(Uuid,Uuid,i32,i32)>=sqlx::query_as("SELECT r.retry_source_record_id,r.blob_id,o.ordinal,r.row_version
        FROM lineup_recognitions r JOIN plan_occurrences o ON o.id=r.occurrence_id WHERE r.task_id=$1")
        .bind(child).fetch_all(&pool).await.unwrap();
    assert_eq!(clone, vec![(one, blob, 1, 2)]);
    let still_original: (Uuid, String) =
        sqlx::query_as("SELECT task_id,attention_reason FROM lineup_recognitions WHERE id=$1")
            .bind(one)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(still_original, (task, "runtime_failure".to_owned()));
    let retry_receipts: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT request_hash,task_id FROM lineup_submission_receipts WHERE key=ANY($1)",
    )
    .bind(vec![
        format!("lineup-retry:{retry_key}"),
        format!("lineup-retry:{other_key}"),
    ])
    .fetch_all(&pool)
    .await
    .unwrap();
    let retry_hash = legacy_hash(
        &json!({"ids":[],"options":{"layout_hint":"left_attack","recognition_mode":"portrait"},"retry":task,"terminal":terminal}),
        false,
    );
    assert_eq!(retry_receipts, vec![(retry_hash, child); 2]);
    assert_eq!(
        post(&app, &retry_path, &cookie, true, &retry).await,
        first_retry
    );
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn legacy_single_dispatch_adopts_original_task_and_creates_only_one_new_task() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let version = source_catalog()["version"].as_str().unwrap().to_owned();
    let [fresh, orphan] = std::array::from_fn(|_| Uuid::new_v4());
    let (terminal, _) = seed(&pool, &version, &[fresh, orphan]).await;
    let app = router(pool.clone(), fixture_storage("http://127.0.0.1:1"));
    let cookie = cookie(&app).await;
    let body = json!({"terminal_id":terminal});
    let legacy_task = Uuid::new_v4();
    let key = format!("lineup:{orphan}");
    let options = json!({"layout_hint":"auto","recognition_mode":"auto"});
    let legacy_payload = json!({"idempotency_key":key,"name":"阵容识别 · 1 张","task_type":"single","source_module":"lineup",
        "logical_content_id":orphan,"parameters":options,"requested_terminal_id":terminal,"requested_target_device_id":null,
        "timeout_seconds":180,"max_retries":0,"record_video":false,"loop":null,"timed":null});
    let digest = legacy_hash(&legacy_payload, true);
    sqlx::query("INSERT INTO task_requests(id,idempotency_key,request_hash,name,task_type,lifecycle_status,source_module,
        logical_content_id,parameters,requested_terminal_id,timeout_seconds,max_retries,record_video,row_version)
        VALUES ($1,$2,$3,'阵容识别 · 1 张','single','active','lineup',$4,$5,$6,180,0,false,1)")
        .bind(legacy_task).bind(key).bind(digest).bind(orphan.to_string()).bind(&options).bind(terminal).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO plan_occurrences (id,task_request_id,ordinal,status,scheduled_for,row_version)
        VALUES (gen_random_uuid(),$1,1,'planned',$2,1)",
    )
    .bind(legacy_task)
    .bind(Utc::now())
    .execute(&pool)
    .await
    .unwrap();
    let (status, detail) = post(
        &app,
        &format!("/api/v1/lineup/records/{orphan}/run"),
        &cookie,
        true,
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["task_id"], json!(legacy_task));
    assert_eq!(detail["row_version"], 2);

    let path = format!("/api/v1/lineup/records/{fresh}/run");
    let (first, replay) = tokio::join!(
        post(&app, &path, &cookie, true, &body),
        post(&app, &path, &cookie, true, &body)
    );
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(first.1["task_id"], replay.1["task_id"]);
    let task: Uuid = first.1["task_id"].as_str().unwrap().parse().unwrap();
    let facts: (i64,i64,i64)=sqlx::query_as("SELECT
        (SELECT count(*) FROM task_requests WHERE source_module='lineup' AND logical_content_id=$1),
        (SELECT count(*) FROM plan_occurrences WHERE task_request_id=$2),
        (SELECT count(*) FROM state_transitions WHERE aggregate_type='task_request' AND aggregate_id=$2)")
        .bind(fresh.to_string()).bind(task).fetch_one(&pool).await.unwrap();
    assert_eq!(facts, (1, 1, 1));
}
