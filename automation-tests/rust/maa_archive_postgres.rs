use std::{
    io::{Cursor, Read},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use tokio::{net::TcpListener, sync::Semaphore};
use zip::ZipArchive;

use super::*;
use crate::{
    maa_archive::{Selection, export},
    storage::Storage,
    terminal_blobs::RANGE_LIMIT,
};

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn archive_exports_pinned_versions_and_ranges_and_rejects_corrupt_resources() {
    let pool = isolated_pool().await;
    let [
        app,
        start,
        process,
        end,
        recovery,
        start_version,
        process_version,
        end_version,
        recovery_version,
        new_version,
        blob,
        correlation,
    ] = std::array::from_fn(|_| Uuid::new_v4());
    let package = format!("com.example.archive{}", app.simple());
    let start_doc = json!({"version":2,"steps":[{"action":"wait","seconds":1}],"script_type":"module_start",
        "target":{"application_package":package},"cleanup_on_finish":false});
    let process_doc = json!({"version":2,"steps":[{"action":"wait","seconds":1,"template_base64":{"$blob":blob},
        "failure_retry":{"enabled":false,"process_script_id":recovery,"max_retries":1}}],
        "script_type":"module_process","target":{"application_package":package},"cleanup_on_finish":false});
    let recovery_doc = json!({"version":2,"steps":[{"action":"wait","seconds":2}],"script_type":"module_process",
        "target":{"application_package":package},"cleanup_on_finish":false});
    let end_doc = json!({"version":2,"steps":[{"action":"cleanup"}],"script_type":"module_end",
        "target":{"application_package":package},"cleanup_on_finish":true});
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO maa_applications (id,package_name,display_name,created_at,updated_at,row_version)
        VALUES ($1,$2,'Archive example',now(),now(),1)").bind(app).bind(&package).execute(&mut *tx).await.unwrap();
    for (id, version, label, kind, document) in [
        (start, start_version, "Start", "module_start", start_doc),
        (
            process,
            process_version,
            "Process",
            "module_process",
            process_doc,
        ),
        (end, end_version, "End", "module_end", end_doc),
        (
            recovery,
            recovery_version,
            "Recovery",
            "module_process",
            recovery_doc,
        ),
    ] {
        sqlx::query("INSERT INTO maa_scripts(id,application_id,name,normalized_name,script_type,status,created_at,updated_at,row_version)
            VALUES ($1,$2,$3,lower($3),$4,'active',now(),now(),1)")
            .bind(id).bind(app).bind(label).bind(kind).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO maa_script_versions(id,script_id,revision,schema_version,manifest_hash,manifest,created_at)
            VALUES ($1,$2,1,2,$3,$4,now())").bind(version).bind(id).bind(al1s_maa::manifest_hash(&document))
            .bind(document).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE maa_scripts SET current_version_id=$2 WHERE id=$1")
            .bind(id)
            .bind(version)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    let body = Bytes::from(vec![b'a'; RANGE_LIMIT + 5]);
    let blob_hash = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(&body))
    };
    sqlx::query("INSERT INTO blob_objects(id,sha256,size_bytes,media_type,object_key,status,row_version,ready_at)
        VALUES ($1,$2,$3,'image/png',$4,'ready',1,now())").bind(blob).bind(&blob_hash).bind(body.len() as i64).bind(format!("archive/{blob}"))
        .execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO maa_script_version_blobs (script_version_id,blob_id,json_pointer,resource_role,ordinal)
        VALUES ($1,$2,'/steps/0/template_base64','template',0)").bind(process_version).bind(blob).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    let input = serde_json::from_value::<StrategyDefinition>(
        json!({"start_script_id":start,"end_script_id":end,
        "process_modules":[{"script_id":process,"wait_after_ms":17},{"script_id":process}]}),
    )
    .unwrap();
    let created = Store::new(pool.clone())
        .create_strategy(
            app,
            "Archive strategy",
            input,
            "archive fixture",
            correlation,
        )
        .await
        .unwrap();
    let strategy =
        serde_json::from_value::<Uuid>(created.body["strategy"]["strategy_id"].clone()).unwrap();
    let replacement = json!({"version":2,"steps":[{"action":"wait","seconds":4}],"script_type":"module_process",
        "target":{"application_package":package},"cleanup_on_finish":false});
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO maa_script_versions(id,script_id,revision,schema_version,manifest_hash,manifest,created_at)
        VALUES ($1,$2,2,2,$3,$4,now())").bind(new_version).bind(process).bind(al1s_maa::manifest_hash(&replacement))
        .bind(&replacement).execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE maa_scripts SET current_version_id=$2 WHERE id=$1")
        .bind(process)
        .bind(new_version)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let corrupt = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let router = Router::new().route(
        "/fixture/{*key}",
        get({
            let corrupt = corrupt.clone();
            let hits = hits.clone();
            let body = body.clone();
            move |headers: HeaderMap| {
                let corrupt = corrupt.clone();
                let hits = hits.clone();
                let body = body.clone();
                async move {
                    let range = headers
                        .get(header::RANGE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default();
                    let (start, end) = if range == format!("bytes=0-{}", RANGE_LIMIT - 1) {
                        (0, RANGE_LIMIT)
                    } else if range == format!("bytes={RANGE_LIMIT}-{}", body.len() - 1) {
                        (RANGE_LIMIT, body.len())
                    } else {
                        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                    };
                    hits.fetch_add(1, Ordering::SeqCst);
                    let content = if start != 0 && corrupt.load(Ordering::SeqCst) {
                        Bytes::from_static(b"abcdf")
                    } else {
                        body.slice(start..end)
                    };
                    (
                        StatusCode::PARTIAL_CONTENT,
                        [
                            (
                                header::CONTENT_RANGE,
                                format!("bytes {start}-{}/{}", end - 1, body.len()),
                            ),
                            (header::CONTENT_TYPE, "image/png".to_owned()),
                        ],
                        content,
                    )
                        .into_response()
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let storage = Storage::new(
        &format!("http://{addr}"),
        "fixture".into(),
        "test-access".into(),
        "test-secret".into(),
        Duration::from_secs(1),
    )
    .unwrap();
    let permit = || Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();

    assert!(matches!(
        export(
            &pool,
            &storage,
            Selection::Script {
                id: process,
                version: process_version
            },
            permit()
        )
        .await,
        Err(Error::Domain {
            code: "script_not_saved",
            ..
        })
    ));
    assert!(matches!(
        export(
            &pool,
            &storage,
            Selection::Script {
                id: start,
                version: new_version
            },
            permit()
        )
        .await,
        Err(Error::Domain {
            code: "script_version_not_found",
            ..
        })
    ));
    let current = export(
        &pool,
        &storage,
        Selection::Script {
            id: process,
            version: new_version,
        },
        permit(),
    )
    .await
    .unwrap();
    let mut current = ZipArchive::new(Cursor::new(current)).unwrap();
    assert_eq!(read_json(&mut current, "scripts/0001.json"), replacement);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let archive = export(&pool, &storage, Selection::Strategy(strategy), permit())
        .await
        .unwrap();
    let mut zip = ZipArchive::new(Cursor::new(archive)).unwrap();
    let manifest = read_json(&mut zip, "manifest.json");
    assert_eq!(manifest["schema"], "al1s-script-archive/v3");
    assert_eq!(
        manifest["strategy"]["modules"][1],
        json!({"source_script_id":process,"wait_after_ms":17})
    );
    assert_eq!(
        manifest["strategy"]["modules"][2]["source_script_id"],
        json!(process)
    );
    assert_eq!(manifest["scripts"][3]["source_script_id"], json!(recovery));
    let pinned = read_json(&mut zip, "scripts/0002.json");
    assert_eq!(pinned["steps"][0]["seconds"], 1);
    use base64::{Engine, engine::general_purpose::STANDARD};
    let encoded = format!("data:image/png;base64,{}", STANDARD.encode(&body));
    assert!(pinned["steps"][0]["template_base64"].as_str() == Some(encoded.as_str()));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let mut extracted = Vec::new();
    zip.by_name(&format!("resources/sha256/{blob_hash}.png"))
        .unwrap()
        .read_to_end(&mut extracted)
        .unwrap();
    assert!(extracted.as_slice() == body.as_ref());
    corrupt.store(true, Ordering::SeqCst);
    assert!(matches!(
        export(&pool, &storage, Selection::Strategy(strategy), permit()).await,
        Err(Error::Domain {
            code: "archive_resource_mismatch",
            ..
        })
    ));
    server.abort();
}

fn read_json(zip: &mut ZipArchive<Cursor<Vec<u8>>>, name: &str) -> Value {
    serde_json::from_reader(zip.by_name(name).unwrap()).unwrap()
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn legacy_import_batches_keep_status_deadlines_and_ordinal_pages() {
    use crate::maa_archive::imports;

    let pool = isolated_pool().await;
    let batch = Uuid::new_v4();
    let created = Utc::now() - chrono::TimeDelta::minutes(31);
    let hash = batch.simple().to_string().repeat(2);
    sqlx::query("INSERT INTO maa_import_batches(id,logical_sha256,archive_sha256,archive_schema,status,script_count,
        application_count,resource_reference_count,unique_resource_count,created_at,row_version)
        VALUES ($1,$2,$2,'al1s-script-archive/v3','processing',2,1,0,0,$3,1)")
        .bind(batch).bind(&hash).bind(created).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO maa_import_items(id,batch_id,archive_ordinal,script_name,status,created_at)
        VALUES (gen_random_uuid(),$1,1,'First','rejected',$2),(gen_random_uuid(),$1,2,'Second','rejected',$2)")
        .bind(batch).bind(created).execute(&pool).await.unwrap();
    let record = imports::batch(&pool, batch).await.unwrap();
    assert_eq!(record["logical_sha256"], hash);
    assert_eq!(record["resource_reference_count"], 0);
    assert_eq!(record["completed_at"], Value::Null);
    let old = imports::operation(&pool, batch).await.unwrap();
    assert_eq!(old["state"], "result_unknown");
    assert_eq!(old["can_cancel"], true);
    let deadline = old["deadline"]
        .as_str()
        .unwrap()
        .parse::<DateTime<Utc>>()
        .unwrap();
    assert_eq!(
        deadline.timestamp_micros(),
        (created + chrono::TimeDelta::minutes(30)).timestamp_micros()
    );
    let page = imports::items(&pool, batch, None, 1).await.unwrap();
    assert_eq!(page["next_after_ordinal"], 1);
    assert_eq!(page["items"][0]["script_name"], "First");
    let next = imports::items(&pool, batch, Some(1), 2).await.unwrap();
    assert_eq!(next["items"][0]["script_name"], "Second");
    assert_eq!(next["next_after_ordinal"], Value::Null);
    assert!(matches!(
        imports::cancel(&pool, batch, 2).await,
        Err(Error::Domain {
            code: "import_not_cancellable",
            ..
        })
    ));
    let done = imports::cancel(&pool, batch, 1).await.unwrap();
    assert_eq!(done["state"], "cancelled");
    assert_eq!(done["can_cancel"], false);
    assert_eq!(done["row_version"], 2);
    assert_eq!(imports::operation(&pool, batch).await.unwrap(), done);
    assert_eq!(imports::cancel(&pool, batch, 1).await.unwrap(), done);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_logs WHERE target_id=$1 AND correlation_id=$1
        AND action='maa.archive_import.cancelled'"
        )
        .bind(batch)
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    assert!(matches!(
        imports::items(&pool, Uuid::new_v4(), None, 10).await,
        Err(Error::Domain {
            code: "import_batch_not_found",
            ..
        })
    ));
}
