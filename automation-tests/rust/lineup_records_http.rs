use super::*;

#[path = "lineup_result_fixture.rs"]
mod fixture;

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn record_pages_preserve_keyset_order_accepted_evidence_and_annotations() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let catalog_version = source_catalog()["version"].as_str().unwrap().to_owned();
    let (terminal, task, executed, cancelled, execution, attempt, blob) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let mut records: Vec<_> = (0..21).map(|_| Uuid::new_v4()).collect();
    records.sort_by(|a, b| b.cmp(a));
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO terminals (id,installation_id,terminal_type,display_name,agent_version,
        service_status,acceptance_status,row_version)
        VALUES ($1,gen_random_uuid(),'linux','lineup fixture','fixture','online','accepting',1)",
    )
    .bind(terminal)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO task_requests (id,idempotency_key,request_hash,name,task_type,lifecycle_status,
        source_module,logical_content_id,parameters,timeout_seconds,max_retries,record_video,row_version)
        VALUES ($1,$2,repeat('a',64),'fixture','batch','completed','lineup_batch','fixture',$3,60,0,false,1)")
        .bind(task).bind(task.to_string()).bind(json!({"layout_hint":"attack","recognition_mode":"text"}))
        .execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO plan_occurrences (id,task_request_id,ordinal,status,row_version)
        VALUES ($1,$3,1,'materialized',1), ($2,$3,2,'cancelled',1)",
    )
    .bind(executed)
    .bind(cancelled)
    .bind(task)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO executions (id,task_request_id,occurrence_id,terminal_id,status,result,
        ended_at,cancel_delivery_delayed,row_version) VALUES ($1,$2,$3,$4,'ended','success',now(),false,1)")
        .bind(execution).bind(task).bind(executed).bind(terminal).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO execution_attempts (id,execution_id,attempt_no,status,result,available_at,
        enqueued_at,ended_at,row_version) VALUES ($1,$2,1,'ended','success',now(),now(),now(),1)",
    )
    .bind(attempt)
    .bind(execution)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO terminal_reports (terminal_id,report_id,report_kind,disposition,attempt_id,
        result_diagnostic,payload_hash,occurred_at,received_at)
        VALUES ($1,gen_random_uuid(),'attempt_result','accepted',$2,$3,repeat('b',64),now(),now()),
          ($1,gen_random_uuid(),'attempt_result','stale',$2,'{}',repeat('c',64),now(),now()+interval '1 day')")
        .bind(terminal).bind(attempt).bind(json!({"lineup":fixture::result(&catalog_version)}))
        .execute(&mut *tx).await.unwrap();
    let key = format!("lineup/{blob}.png");
    sqlx::query("INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,ready_at,row_version)
        VALUES ($1,$2,1,'image/png',$3,'ready',now(),1)")
        .bind(blob).bind(format!("{:x}", Sha256::digest(key.as_bytes()))).bind(key)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO lineup_recognitions (id,blob_id,name,width,height,catalog_version,created_at,row_version)
        SELECT id,$2,'fixture record',10,10,$3,now()+interval '1 year',1 FROM unnest($1::uuid[]) AS r(id)")
        .bind(&records).bind(blob).bind(&catalog_version).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO lineup_recognitions (id,blob_id,name,width,height,catalog_version,created_at,row_version)
        SELECT gen_random_uuid(),$1,'older fixture',10,10,$2,now()-interval '1 year',1 FROM generate_series(1,2100)")
        .bind(blob).bind(&catalog_version).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "UPDATE lineup_recognitions SET task_id=$1,occurrence_id=$2,terminal_id=$3 WHERE id=$4",
    )
    .bind(task)
    .bind(executed)
    .bind(terminal)
    .bind(records[0])
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE lineup_recognitions SET task_id=$1,occurrence_id=$2,terminal_id=$3 WHERE id=$4",
    )
    .bind(task)
    .bind(cancelled)
    .bind(terminal)
    .bind(records[1])
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO lineup_annotations (record_id,version,state,attack_size,defense_size,updated_at)
        VALUES ($1,2,'confirmed',1,0,now())").bind(records[1]).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO lineup_annotation_slots (record_id,side,slot_index,student_id)
        VALUES ($1,'attack',0,10002)",
    )
    .bind(records[1])
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO lineup_annotation_regions (record_id,side,slot_index,kind,x,y,width,height)
        VALUES ($1,'attack',0,'portrait',0,0,2,3),($1,'attack',0,'name',2,4,5,6)",
    )
    .bind(records[1])
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let app = router(pool.clone(), fixture_storage("http://127.0.0.1:1"));
    let cookie = cookie(&app).await;
    let page = json_body(get(&app, "/api/v1/lineup/records", Some(&cookie)).await).await;
    let order: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].clone())
        .collect();
    assert_eq!(json!(order), json!(records[..20]));
    assert_eq!(page["next_cursor"], json!(records[19]));
    let next = json_body(
        get(
            &app,
            &format!("/api/v1/lineup/records?cursor={}", records[19]),
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(next["items"][0]["id"], json!(records[20]));
    let response = get(
        &app,
        &format!("/api/v1/lineup/records?cursor={}", Uuid::new_v4()),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(response).await["code"], "lineup_cursor_not_found");

    let recognized = &page["items"][0];
    assert_eq!(recognized["state"], "success");
    assert_eq!(recognized["recognition_mode"], "text");
    assert_eq!(recognized["result"]["slots"][0]["selected_id"], 10000);
    assert_eq!(recognized["result"]["slots"][0]["evidence"], "text_only");
    assert_eq!(recognized["attention_reason"], "none");
    assert_eq!(recognized["usable_result"], recognized["result"]);
    let annotated = &page["items"][1];
    assert_eq!(annotated["state"], "cancelled");
    assert!(annotated["result"].is_null());
    assert_eq!(
        annotated["annotation"]["slots"][0]["regions"][0]["kind"],
        "name"
    );
    assert_eq!(annotated["usable_result"]["source"], "annotation");
    assert_eq!(
        annotated["usable_result"]["slots"][0]["box"],
        json!([2, 4, 5, 6])
    );

    let task_path = format!("/api/v1/lineup/tasks/{task}");
    let response = get(&app, &task_path, None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = get(&app, &task_path, Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let task_page = json_body(response).await;
    assert_eq!(task_page["name"], "阵容识别 · 2 张");
    assert_eq!(
        task_page["summary"],
        json!({"total":2,"finished":2,"usable":2,"needs_attention":0,"failure":0,"running":0})
    );
    assert_eq!(task_page["items"][0]["ordinal"], 1);
    assert_eq!(task_page["items"][1]["ordinal"], 2);
    assert!(task_page["next_cursor"].is_null());
    let response = get(
        &app,
        &format!("{task_path}?after=1&category=usable"),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let usable = json_body(response).await;
    assert_eq!(usable["items"].as_array().unwrap().len(), 1);
    assert_eq!(usable["items"][0]["id"], json!(records[1]));
    let response = get(&app, &format!("{task_path}?after=201"), Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = get(
        &app,
        &format!("/api/v1/lineup/tasks/{}", Uuid::new_v4()),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(response).await["code"], "lineup_task_not_found");

    let missing = Uuid::new_v4();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/lineup/records/query")
                .header(header::COOKIE, &cookie)
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"record_ids":[records[1],missing,records[0],records[1],missing]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let batch = json_body(response).await;
    assert_eq!(
        batch,
        json!({"items":[annotated,recognized],"missing_ids":[missing]})
    );

    let scoped = get(
        &app,
        &format!(
            "/api/v1/lineup/records/{}/annotation?task_id={task}",
            records[1]
        ),
        Some(&cookie),
    )
    .await;
    assert_eq!(scoped.status(), StatusCode::OK);
    assert_eq!(json_body(scoped).await, *annotated);
    let mut students = vec![None; 12];
    students[0] = Some(10000);
    students[1] = Some(10000);
    let duplicate = json!({"expected_version":1,"student_ids":students});
    let response = put_label(&app, records[0], "review", &cookie, true, &duplicate).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await["code"],
        "lineup_duplicate_student"
    );
    students[1] = None;
    students[6] = Some(10001);
    let absent = json!({"expected_version":1,"student_ids":students});
    let response = put_label(&app, records[0], "review", &cookie, true, &absent).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await["code"], "lineup_side_absent");
    students[0] = None;
    students[6] = None;
    let review = json!({"expected_version":1,"student_ids":students});
    let response = put_label(&app, records[0], "review", &cookie, true, &review).await;
    assert_eq!(response.status(), StatusCode::OK);
    let reviewed = json_body(response).await;
    assert_eq!(reviewed["row_version"], 2);
    assert_eq!(reviewed["attention_reason"], "unresolved");
    assert_eq!(reviewed["result"], recognized["result"]);
    let persisted: (bool, String) = sqlx::query_as(
        "SELECT needs_attention,attention_reason FROM lineup_recognitions WHERE id=$1",
    )
    .bind(records[0])
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(persisted, (true, "unresolved".to_owned()));
    let response = put_label(&app, records[0], "review", &cookie, true, &review).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(json_body(response).await["code"], "lineup_version_conflict");

    let response = get(
        &app,
        &format!("{task_path}?category=attention"),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let pending = json_body(response).await;
    assert_eq!(pending["summary"]["needs_attention"], 1);
    assert_eq!(pending["summary"]["usable"], 1);
    assert_eq!(pending["items"].as_array().unwrap().len(), 1);
    assert_eq!(pending["items"][0]["id"], json!(records[0]));
    verify_annotation_queue(&app, &pool, task, blob, &catalog_version, &cookie).await;

    sqlx::query("UPDATE terminal_reports SET result_diagnostic='{}' WHERE attempt_id=$1 AND disposition='accepted'")
        .bind(attempt).execute(&pool).await.unwrap();
    let detail = json_body(
        get(
            &app,
            &format!("/api/v1/lineup/records/{}", records[0]),
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(detail["state"], "failure");
    assert_eq!(detail["error_code"], "lineup_result_invalid");
    assert_eq!(detail["attention_reason"], "runtime_failure");
    assert!(detail["usable_result"].is_null());
}

async fn verify_annotation_queue(
    app: &Router,
    pool: &PgPool,
    task: Uuid,
    blob: Uuid,
    catalog: &str,
    cookie: &str,
) {
    let mut pending_tasks: Vec<_> = (0..21).map(|_| Uuid::new_v4()).collect();
    pending_tasks.sort_by(|a, b| b.cmp(a));
    sqlx::query("WITH seeded AS (
        INSERT INTO task_requests (id,idempotency_key,request_hash,name,task_type,lifecycle_status,source_module,
            logical_content_id,parameters,timeout_seconds,max_retries,record_video,row_version,created_at)
        SELECT id,id::text,repeat('a',64),'queue fixture','single','completed','lineup',id::text,'{}',60,0,false,1,
            now()+interval '2 years' FROM unnest($1::uuid[]) ids(id) RETURNING id
    ) INSERT INTO lineup_recognitions (id,blob_id,task_id,name,width,height,catalog_version,created_at,row_version,needs_attention,attention_reason)
      SELECT gen_random_uuid(),$2,id,'fixture',10,10,$3,now(),1,true,'unresolved' FROM seeded")
        .bind(&pending_tasks).bind(blob).bind(catalog).execute(pool).await.unwrap();
    let page = json_body(get(app, "/api/v1/lineup/annotation-tasks", Some(cookie)).await).await;
    let ids: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["task_id"].clone())
        .collect();
    assert_eq!(json!(ids), json!(pending_tasks[..20]));
    assert_eq!(page["next_cursor"], json!(pending_tasks[19]));
    let next = json_body(
        get(
            app,
            &format!(
                "/api/v1/lineup/annotation-tasks?cursor={}",
                pending_tasks[19]
            ),
            Some(cookie),
        )
        .await,
    )
    .await;
    assert_eq!(next["items"][0]["task_id"], json!(pending_tasks[20]));
    let actual = next["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["task_id"] == json!(task))
        .unwrap();
    assert_eq!(actual["summary"]["needs_attention"], 1);
    let missing = json_body(
        get(
            app,
            &format!("/api/v1/lineup/annotation-tasks?cursor={}", Uuid::new_v4()),
            Some(cookie),
        )
        .await,
    )
    .await;
    assert_eq!(missing, json!({"items":[],"next_cursor":null}));
}
