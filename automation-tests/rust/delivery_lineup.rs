use std::sync::Arc;

use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::TimeDelta;
use tower::ServiceExt;

use super::*;
use crate::{
    credentials::new_secret,
    http::{RequestId, delivery_routes},
    lineup::{self, Catalog},
    package::{FrozenExecution, persist_queued},
};

#[path = "lineup_result_fixture.rs"]
mod fixture;

struct Delivery {
    terminal: Uuid,
    authorization: String,
    record: Uuid,
    execution: Uuid,
    attempt: Uuid,
    package: Uuid,
    lease: Option<Uuid>,
    permit: Option<Uuid>,
}

fn signer() -> PermitSigner {
    PermitSigner::new("lineup-proof-local-signing-key-for-tests".to_owned(), 86400).unwrap()
}

async fn seed(pool: &PgPool, catalog: &Catalog, running: bool) -> Delivery {
    let [
        terminal,
        task,
        occurrence,
        record,
        blob,
        execution,
        snapshot,
    ] = std::array::from_fn(|_| Uuid::new_v4());
    let logical = record.to_string();
    let source = if running { "lineup_batch" } else { "lineup" };
    let (credential, digest) = new_secret().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO terminals (id,installation_id,terminal_type,display_name,agent_version,
        service_status,acceptance_status,row_version)
        VALUES ($1,gen_random_uuid(),'linux','lineup delivery fixture','fixture','online','accepting',1)")
        .bind(terminal).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO terminal_credentials (id,terminal_id,secret_digest,row_version)
        VALUES (gen_random_uuid(),$1,$2,1)",
    )
    .bind(terminal)
    .bind(digest)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO task_requests (id,idempotency_key,request_hash,name,task_type,lifecycle_status,
        source_module,logical_content_id,parameters,requested_terminal_id,timeout_seconds,max_retries,record_video,row_version)
        VALUES ($1,$2,repeat('a',64),'lineup fixture',$3,'active',$4,$5,'{}',$6,60,0,false,1)")
        .bind(task).bind(task.to_string()).bind(if running { "batch" } else { "single" })
        .bind(source).bind(&logical).bind(terminal).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO plan_occurrences (id,task_request_id,ordinal,status,row_version)
        VALUES ($1,$2,1,'materialized',1)",
    )
    .bind(occurrence)
    .bind(task)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,ready_at,row_version)
        VALUES ($1,$2,1,'image/png',$3,'ready',now(),1)")
        .bind(blob).bind(format!("{:x}", Sha256::digest(blob.as_bytes()))).bind(format!("lineup/{blob}.png"))
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO lineup_recognitions
        (id,blob_id,task_id,occurrence_id,terminal_id,name,width,height,catalog_version,created_at,row_version)
        VALUES ($1,$2,$3,$4,$5,'lineup fixture',10,10,$6,now(),1)")
        .bind(record).bind(blob).bind(task).bind(running.then_some(occurrence))
        .bind(terminal).bind(&catalog.version).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO executions (id,task_request_id,occurrence_id,terminal_id,status,cancel_delivery_delayed,row_version)
        VALUES ($1,$2,$3,$4,$5,false,1)")
        .bind(execution).bind(task).bind(occurrence).bind(terminal).bind(if running { "running" } else { "queued" })
        .execute(&mut *tx).await.unwrap();
    let frozen = FrozenExecution {
        execution_id: execution,
        snapshot_id: snapshot,
        terminal_id: terminal,
        target_device_id: None,
        schema_version: 1,
        source_module: source.to_owned(),
        logical_content_id: logical,
        revision_id: catalog.version.clone(),
        manifest_hash: "a".repeat(64),
        manifest: Default::default(),
        parameters: Default::default(),
        capability_requirements: Default::default(),
        timeout_seconds: 60,
        max_retries: 0,
        record_video: false,
    };
    sqlx::query("INSERT INTO execution_snapshots (id,execution_id,source_module,logical_content_id,revision_id,
        schema_version,manifest_hash,manifest,parameters,capability_requirements,terminal_id,timeout_seconds,max_retries,record_video)
        VALUES ($1,$2,$3,$4,$5,1,$6,'{}','{}',$7,$8,60,0,false)")
        .bind(snapshot).bind(execution).bind(source).bind(&frozen.logical_content_id)
        .bind(&frozen.revision_id).bind(&frozen.manifest_hash).bind(json!(frozen.capability_requirements))
        .bind(terminal).execute(&mut *tx).await.unwrap();
    let now = Utc::now();
    let queued = persist_queued(&mut tx, &frozen, 1, now).await.unwrap();
    let hash = sqlx::query_scalar::<_, String>(
        "UPDATE task_packages SET status='accepted',accepted_at=now()
        WHERE id=$1 RETURNING package_hash",
    )
    .bind(queued.package)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let mut lease = None;
    let mut offline_permit = None;
    if running {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO execution_leases (id,terminal_id,lease_kind,owner_kind,owner_id,acquired_at,expires_at,row_version)
            VALUES ($1,$2,'execution','execution_attempt',$3,now(),now()+interval '1 day',1)")
            .bind(id).bind(terminal).bind(queued.attempt).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE execution_attempts SET status='running',lease_id=$2,started_at=now() WHERE id=$1")
            .bind(queued.attempt).bind(id).execute(&mut *tx).await.unwrap();
        lease = Some(id);
    } else {
        let id = Uuid::new_v4();
        permit::issue(
            &mut tx,
            &signer(),
            &permit::Permit {
                id,
                attempt: queued.attempt,
                package: queued.package,
                execution,
                terminal,
                target: None,
                hash,
                version: 1,
                digest: String::new(),
                status: "issued".to_owned(),
                issued_at: now - TimeDelta::hours(2),
                expires_at: now - TimeDelta::hours(1),
                row_version: 1,
            },
        )
        .await
        .unwrap();
        offline_permit = Some(id);
    }
    tx.commit().await.unwrap();
    Delivery {
        terminal,
        authorization: format!("Bearer {terminal}.{credential}"),
        record,
        execution,
        attempt: queued.attempt,
        package: queued.package,
        lease,
        permit: offline_permit,
    }
}

async fn submit(
    app: &Router,
    input: &Delivery,
    action: &str,
    payload: &Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/terminal/attempts/{}/{action}",
                input.attempt
            ))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, &input.authorization)
            .body(Body::from(payload.to_string()))
            .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn attention(pool: &PgPool, record: Uuid) -> (bool, String, i32) {
    sqlx::query_as(
        "SELECT needs_attention,attention_reason,row_version FROM lineup_recognitions WHERE id=$1",
    )
    .bind(record)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn accepted_lineup_reports_update_attention_and_replay_or_stale_leave_it_alone() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let catalog = Arc::new(Catalog::load(&lineup::asset_directory()).unwrap());
    let app = delivery_routes(pool.clone(), signer(), catalog.clone()).layer(Extension(RequestId(
        "lineup-delivery-proof".parse().unwrap(),
    )));
    let normal = seed(&pool, &catalog, true).await;
    let mut evidence = fixture::result(&catalog.version);
    evidence["slots"][0]["image_id"] = json!(10002);
    let report = Uuid::new_v4();
    let mut body = json!({"report_id":report,"package_id":normal.package,"lease_id":normal.lease.unwrap(),
        "lease_version":1,"result":"success","occurred_at":Utc::now(),"diagnostic":{"lineup":evidence}});

    let constraint = format!("fixture_attention_{}", Uuid::new_v4().simple());
    sqlx::query(&format!(
        "ALTER TABLE lineup_recognitions ADD CONSTRAINT {constraint}
        CHECK (id <> '{}'::uuid OR NOT needs_attention)",
        normal.record
    ))
    .execute(&pool)
    .await
    .unwrap();
    let (status, response) = submit(&app, &normal, "result", &body).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{response}");
    let state: (String, String, bool, i64) = sqlx::query_as("SELECT e.status,a.status,l.released_at IS NULL,
         (SELECT count(*) FROM terminal_reports p WHERE p.terminal_id=$2 AND p.report_id=$3)
         FROM executions e JOIN execution_attempts a ON a.execution_id=e.id JOIN execution_leases l ON l.id=a.lease_id
         WHERE e.id=$1").bind(normal.execution).bind(normal.terminal).bind(report).fetch_one(&pool).await.unwrap();
    assert_eq!(state, ("running".to_owned(), "running".to_owned(), true, 0));
    assert_eq!(
        attention(&pool, normal.record).await,
        (false, "none".to_owned(), 1)
    );
    sqlx::query(&format!(
        "ALTER TABLE lineup_recognitions DROP CONSTRAINT {constraint}"
    ))
    .execute(&pool)
    .await
    .unwrap();

    let (status, response) = submit(&app, &normal, "result", &body).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["disposition"], "accepted");
    assert_eq!(
        attention(&pool, normal.record).await,
        (true, "conflict".to_owned(), 1)
    );
    let stored: (String, Value) = sqlx::query_as("SELECT disposition,result_diagnostic FROM terminal_reports WHERE terminal_id=$1 AND report_id=$2")
        .bind(normal.terminal).bind(report).fetch_one(&pool).await.unwrap();
    assert_eq!(stored, ("accepted".to_owned(), json!({"lineup":evidence})));
    sqlx::query(
        "UPDATE lineup_recognitions SET needs_attention=false,attention_reason='none' WHERE id=$1",
    )
    .bind(normal.record)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        submit(&app, &normal, "result", &body).await,
        (StatusCode::OK, response)
    );
    body["report_id"] = json!(Uuid::new_v4());
    let (status, response) = submit(&app, &normal, "result", &body).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["disposition"], "stale");
    assert_eq!(
        attention(&pool, normal.record).await,
        (false, "none".to_owned(), 1)
    );

    let legacy = seed(&pool, &catalog, false).await;
    let prestart = json!({"report_id":Uuid::new_v4(),"package_id":legacy.package,
        "offline_permit_id":legacy.permit.unwrap(),"occurred_at":Utc::now()});
    let (status, response) = submit(&app, &legacy, "prestart-failure", &prestart).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["disposition"], "accepted");
    assert_eq!(
        attention(&pool, legacy.record).await,
        (true, "runtime_failure".to_owned(), 1)
    );
    assert_eq!(
        submit(&app, &legacy, "prestart-failure", &prestart).await,
        (StatusCode::OK, response)
    );
}
