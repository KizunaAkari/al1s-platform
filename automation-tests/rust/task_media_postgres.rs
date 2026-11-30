use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::Path,
    http::{HeaderMap, Response, StatusCode, header},
    routing::get,
};
use futures_util::TryStreamExt;
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use super::*;

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn preview_abort_and_corruption_cannot_unlock_failure_confirmation() {
    let url = std::env::var("AL1S_TEST_DATABASE_URL")
        .expect("configure the isolated task media database");
    let options = url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse::<PgConnectOptions>()
        .unwrap_or_else(|_| panic!("invalid isolated task media database URL"));
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap_or_else(|_| panic!("cannot reach isolated task media database"));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT version_num FROM public.alembic_version")
            .fetch_all(&pool)
            .await
            .unwrap()
            .len(),
        1
    );
    let [
        terminal,
        task,
        occurrence,
        execution,
        attempt,
        image,
        video,
        image_blob,
        video_blob,
        legacy,
    ] = std::array::from_fn::<_, 10, _>(|_| Uuid::new_v4());
    let image_bytes = format!("fixture/screenshot/{image}").into_bytes();
    let video_bytes = format!("fixture/video/{video}").into_bytes();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO terminals (id,installation_id,terminal_type,display_name,agent_version,
        service_status,acceptance_status,row_version)
        VALUES ($1,gen_random_uuid(),'linux','media fixture','fixture','online','accepting',1)",
    )
    .bind(terminal)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO task_requests (id,idempotency_key,request_hash,name,task_type,lifecycle_status,
        source_module,logical_content_id,parameters,timeout_seconds,max_retries,record_video,row_version)
        VALUES ($1,$2,repeat('a',64),'fixture','single','completed','maa','script:fixture','{}',60,0,true,1)")
        .bind(task).bind(task.to_string()).execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO plan_occurrences (id,task_request_id,ordinal,status,row_version)
        VALUES ($1,$2,1,'materialized',1)",
    )
    .bind(occurrence)
    .bind(task)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO executions (id,task_request_id,occurrence_id,terminal_id,status,result,
        ended_at,cancel_delivery_delayed,row_version)
        VALUES ($1,$2,$3,$4,'ended','failure',now(),false,1)",
    )
    .bind(execution)
    .bind(task)
    .bind(occurrence)
    .bind(terminal)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO execution_attempts (id,execution_id,attempt_no,status,result,available_at,
        enqueued_at,ended_at,row_version) VALUES ($1,$2,1,'ended','failure',now(),now(),now(),1)",
    )
    .bind(attempt)
    .bind(execution)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO terminal_reports (terminal_id,report_id,report_kind,disposition,attempt_id,
        result_diagnostic,payload_hash,occurred_at,received_at)
        VALUES ($1,gen_random_uuid(),'attempt_result','accepted',$2,$3,repeat('b',64),now(),now())",
    )
    .bind(terminal)
    .bind(attempt)
    .bind(json!({"failure_screenshot":{"artifact_id":legacy},
            "failure_diagnosis":{"message":"fixture failure"}}))
    .execute(&mut *tx)
    .await
    .unwrap();
    for (artifact, blob, idem, kind, media, name, bytes) in [
        (
            image,
            image_blob,
            legacy,
            "screenshot",
            "image/png",
            "fixture.png",
            &image_bytes,
        ),
        (
            video,
            video_blob,
            video,
            "video",
            "video/mp4",
            "fixture.mp4",
            &video_bytes,
        ),
    ] {
        let hash = format!("{:x}", Sha256::digest(bytes));
        sqlx::query("INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,row_version,ready_at)
            VALUES ($1,$2,$3,$4,$5,'ready',1,now())").bind(blob).bind(&hash).bind(bytes.len() as i64)
            .bind(media).bind(blob.to_string()).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO terminal_artifacts (id,terminal_id,owner_kind,owner_id,artifact_kind,
            file_name,expected_sha256,expected_size_bytes,media_type,object_key,status,idempotency_key,
            expires_at,completed_at,blob_id,created_at,row_version)
            VALUES ($1,$2,'formal_attempt',$3,$4,$5,$6,$7,$8,$9,'ready',$10,now()+interval '1 day',now(),$11,now(),1)")
            .bind(artifact).bind(terminal).bind(attempt).bind(kind).bind(name).bind(hash).bind(bytes.len() as i64)
            .bind(media).bind(format!("artifacts/{terminal}/{artifact}")).bind(idem.to_string()).bind(blob)
            .execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    let objects = Arc::new(HashMap::from([
        (image_blob, image_bytes.clone()),
        (video_blob, video_bytes.clone()),
    ]));
    let corrupted = Arc::new(AtomicBool::new(false));
    let clock = corrupted.clone();
    let app = Router::new().route(
        "/fixtures/{key}",
        get(move |Path(key): Path<Uuid>, headers: HeaderMap| {
            let (objects, clock) = (objects.clone(), clock.clone());
            async move {
                let bytes = &objects[&key];
                let (left, right) = headers[header::RANGE]
                    .to_str()
                    .unwrap()
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                let (left, right) = (
                    left.parse::<usize>().unwrap(),
                    right.parse::<usize>().unwrap(),
                );
                let mut range = bytes[left..=right].to_vec();
                if clock.load(Ordering::SeqCst) {
                    range[0] ^= 1;
                }
                Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_LENGTH, range.len())
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {left}-{right}/{}", bytes.len()),
                    )
                    .body(Body::from(range))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let storage = Storage::new(
        &endpoint,
        "fixtures".into(),
        "local-fixture".into(),
        "local-fixture".into(),
        Duration::from_secs(3),
    )
    .unwrap();
    let store = Store::new(pool.clone(), storage);
    let screenshot = |preview| Source::Screenshot {
        task,
        attempt,
        artifact: legacy,
        preview,
    };
    let download = |preview| {
        let store = &store;
        let source = screenshot(preview);
        async move {
            let meta = store.metadata(source).await.unwrap();
            store
                .stream(source, meta)
                .try_collect::<Vec<Vec<u8>>>()
                .await
                .map(|chunks| chunks.concat())
        }
    };
    assert!(matches!(
        store.confirm(task, attempt).await,
        Err(Error::Conflict("screenshot_download_required", _))
    ));
    let source = screenshot(false);
    let meta = store.metadata(source).await.unwrap();
    {
        use futures_util::{StreamExt, pin_mut};
        let body = store.stream(source, meta);
        pin_mut!(body);
        assert_eq!(body.next().await.unwrap().unwrap(), image_bytes);
    }
    assert!(matches!(
        store.confirm(task, attempt).await,
        Err(Error::Conflict("screenshot_download_required", _))
    ));
    assert_eq!(download(true).await.unwrap(), image_bytes);
    assert!(matches!(
        store.confirm(task, attempt).await,
        Err(Error::Conflict("screenshot_download_required", _))
    ));
    corrupted.store(true, Ordering::SeqCst);
    assert!(download(false).await.is_err());
    assert!(matches!(
        store.confirm(task, attempt).await,
        Err(Error::Conflict("screenshot_download_required", _))
    ));
    corrupted.store(false, Ordering::SeqCst);
    assert_eq!(download(false).await.unwrap(), image_bytes);
    store.confirm(task, attempt).await.unwrap();
    store.confirm(task, attempt).await.unwrap();
    assert!(store.metadata(screenshot(true)).await.is_err());
    assert_eq!(
        store.details(task, None, Some(execution)).await.unwrap()["items"][0]["confirmed"],
        true
    );
    let (_, range) = store
        .range(
            Source::Recording {
                task,
                artifact: video,
            },
            2,
            4,
        )
        .await
        .unwrap();
    assert_eq!(range, video_bytes[2..=4]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM gc_jobs WHERE blob_id=$1")
            .bind(image_blob)
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
    server.abort();
}
