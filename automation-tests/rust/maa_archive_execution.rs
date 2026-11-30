use std::{
    collections::HashMap,
    io::Write,
    path::Path as FsPath,
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    body::{Body, Bytes, to_bytes},
    http::Method,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use super::*;
use crate::maa_catalog::isolated_catalog_pool;

#[derive(Default)]
struct Objects {
    entries: Mutex<HashMap<String, (Bytes, String)>>,
    cancel_on_put: Mutex<Option<CancellationToken>>,
    incorrect_head: AtomicBool,
    puts: AtomicUsize,
    gets: AtomicUsize,
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn import_routes_publish_atomically_preserve_receipts_and_clean_failed_resources() {
    let pool = isolated_catalog_pool().await;
    let [app, start, end, archive_blob] = std::array::from_fn(|_| Uuid::new_v4());
    let package = format!("com.example.execution{}", app.simple());
    sqlx::query("INSERT INTO maa_applications(id,package_name,display_name,created_at,updated_at,row_version)
        VALUES ($1,$2,'Existing category',now(),now(),1)").bind(app).bind(&package).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO maa_scripts (id,application_id,name,normalized_name,script_type,status,created_at,updated_at,row_version)
        VALUES ($1,$3,'Keep start','keep start','module_start','validation_pending',now(),now(),4),
               ($2,$3,'Keep end','keep end','module_end','validation_pending',now(),now(),5)")
        .bind(start).bind(end).bind(app).execute(&pool).await.unwrap();
    let prefix = app.simple().to_string();
    let main_source = Uuid::from_u128(12);
    let recovery_source = Uuid::from_u128(13);
    let resource = format!("image-{prefix}");
    let template = format!(
        "data:image/png;base64,{}",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &resource)
    );
    let scripts = vec![
        fixture_script(
            &package,
            Uuid::from_u128(11),
            "Archive start",
            "module_start",
            json!({"action":"start"}),
        ),
        fixture_script(
            &package,
            main_source,
            "Imported workflow",
            "module_process",
            json!({"action":"wait_image","template_base64":template,
            "failure_retry":{"enabled":true,"process_script_id":recovery_source,"max_retries":1}}),
        ),
        fixture_script(
            &package,
            recovery_source,
            "Recovery process",
            "module_process",
            json!({"action":"wait","seconds":2}),
        ),
        fixture_script(
            &package,
            Uuid::from_u128(14),
            "Archive end",
            "module_end",
            json!({"action":"cleanup"}),
        ),
    ];
    let strategy_manifest = json!({"name":"Restored strategy","default_parameters":{},"modules":[
        {"source_script_id":Uuid::from_u128(11),"wait_after_ms":0},{"source_script_id":main_source,"wait_after_ms":100},
        {"source_script_id":Uuid::from_u128(14),"wait_after_ms":0}]});
    let archive = python_archive(&scripts, Some(strategy_manifest.clone()));
    let object = format!("fixture/source-{prefix}.zip");
    sqlx::query("INSERT INTO blob_objects(id,sha256,size_bytes,media_type,object_key,status,row_version,ready_at)
        VALUES ($1,$2,$3,'application/zip',$4,'ready',1,now())")
        .bind(archive_blob).bind(hash(&archive)).bind(archive.len() as i64).bind(&object).execute(&pool).await.unwrap();

    let objects = Arc::new(Objects::default());
    let (storage, server) = if let Some(storage) = crate::storage::seaweed_fixture("archives").await
    {
        let (size, mime) = storage
            .put_and_head(&object, "application/zip", archive.to_vec())
            .await
            .unwrap();
        assert_eq!(size, Some(archive.len() as i64));
        assert_eq!(mime.as_deref(), Some("application/zip"));
        (storage, None)
    } else {
        objects
            .entries
            .lock()
            .unwrap()
            .insert(object, (archive.clone(), "application/zip".into()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let s3 = Router::new()
            .route(
                "/fixture/{*key}",
                get(object_get).put(object_put).head(object_head),
            )
            .with_state(objects.clone());
        let server = tokio::spawn(async move { axum::serve(listener, s3).await.unwrap() });
        let storage = Storage::new(
            &format!("http://{addr}"),
            "fixture".into(),
            "fixture-access".into(),
            "fixture-secret".into(),
            Duration::from_secs(5),
        )
        .unwrap();
        (storage, Some(server))
    };
    let admin = Arc::new(AdminSessions::new("test-only-archive-pass", false, vec![]));
    let tasks = TaskTracker::new();
    let shutdown = CancellationToken::new();
    let app_http = maa_archive_routes(
        pool.clone(),
        storage.clone(),
        admin.clone(),
        tasks.clone(),
        shutdown.clone(),
    )
    .merge(admin::router(admin.clone()))
    .layer(Extension(RequestId("fixture".parse().unwrap())));
    let authenticated = app_http
        .clone()
        .oneshot(post_request(
            "/api/v1/auth/login",
            "application/json",
            Bytes::from_static(b"{\"password\":\"test-only-archive-pass\"}"),
            None,
            None,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(authenticated.status(), StatusCode::OK);
    let cookie = authenticated.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let selection = json!({"target_applications":{(package.clone()):app},"confirmed_overwrites":{(start.to_string()):4,(end.to_string()):5}});
    let mut interrupted_id = None;
    if server.is_some() {
        let stop = CancellationToken::new();
        *objects.cancel_on_put.lock().unwrap() = Some(stop.clone());
        let interrupted_tasks = TaskTracker::new();
        let interrupted = maa_archive_routes(
            pool.clone(),
            storage,
            admin,
            interrupted_tasks.clone(),
            stop,
        )
        .layer(Extension(RequestId("fixture-shutdown".parse().unwrap())))
        .oneshot(post_request(
            "/api/v1/maa/imports/operations",
            "application/zip",
            archive.clone(),
            Some(&cookie),
            Some(&selection),
            None,
        ))
        .await
        .unwrap();
        assert_eq!(interrupted.status(), StatusCode::ACCEPTED);
        let stopped = body_json(interrupted).await;
        let stopped_id: Uuid = serde_json::from_value(stopped["operation_id"].clone()).unwrap();
        interrupted_tasks.close();
        tokio::time::timeout(Duration::from_secs(5), interrupted_tasks.wait())
            .await
            .unwrap();
        let batch = imports::batch(&pool, stopped_id).await.unwrap();
        assert_eq!(batch["status"], "failed", "{batch}");
        assert_eq!(batch["error_code"], "archive_import_interrupted");
        let cleanup = sqlx::query_as::<_, (String, bool)>(
            "SELECT b.status,j.available_at<=now()
            FROM blob_objects b JOIN gc_jobs j ON j.blob_id=b.id WHERE b.sha256=$1",
        )
        .bind(hash(resource.as_bytes()))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(cleanup, ("quarantined".to_owned(), true));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM maa_import_items WHERE batch_id=$1")
                .bind(stopped_id)
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
        assert_eq!(objects.puts.load(Ordering::SeqCst), 1);
        interrupted_id = Some(stopped_id);
    }
    let submit = app_http
        .clone()
        .oneshot(post_request(
            "/api/v1/maa/imports/operations",
            "application/zip",
            archive.clone(),
            Some(&cookie),
            Some(&selection),
            None,
        ))
        .await
        .unwrap();
    let status = submit.status();
    let location = submit
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let operation = body_json(submit).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{operation}");
    let id = serde_json::from_value::<Uuid>(operation["operation_id"].clone()).unwrap();
    if let Some(stopped_id) = interrupted_id {
        assert_eq!(id, stopped_id);
    }
    assert_eq!(location, format!("/api/v1/maa/imports/{id}/operation"));
    tasks.close();
    tokio::time::timeout(Duration::from_secs(15), tasks.wait())
        .await
        .unwrap();
    let batch = imports::batch(&pool, id).await.unwrap();
    assert_eq!(batch["status"], "completed", "{batch}");
    let strategy =
        sqlx::query_scalar::<_, Uuid>("SELECT strategy_id FROM maa_import_batches WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM maa_strategies WHERE id=$1 AND current_version_id IS NOT NULL"
        )
        .bind(strategy)
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    let (manifest,referenced)=sqlx::query_as::<_,(Value,Uuid)>("SELECT v.manifest,r.blob_id FROM maa_import_items i JOIN maa_script_versions v ON v.id=i.script_version_id
        JOIN maa_script_version_blobs r ON r.script_version_id=v.id WHERE i.batch_id=$1 AND i.archive_ordinal=2")
        .bind(id).fetch_one(&pool).await.unwrap();
    let target = sqlx::query_scalar::<_, Uuid>(
        "SELECT script_id FROM maa_import_items WHERE batch_id=$1 AND archive_ordinal=3",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        manifest["steps"][0]["failure_retry"]["process_script_id"],
        json!(target)
    );
    assert_eq!(
        manifest["steps"][0]["template_base64"]["$blob"],
        json!(referenced)
    );
    if server.is_some() {
        assert_eq!(objects.puts.load(Ordering::SeqCst), 2);
    }

    let controlled = json!({"archive_blob_id":archive_blob,"target_applications":selection["target_applications"],"confirmed_overwrites":selection["confirmed_overwrites"]});
    let key = format!("archive-execution-{prefix}");
    for expected in ["false", "true"] {
        let replay = app_http
            .clone()
            .oneshot(post_request(
                "/api/v1/maa/imports",
                "application/json",
                Bytes::from(controlled.to_string()),
                Some(&cookie),
                None,
                Some(&key),
            ))
            .await
            .unwrap();
        let status = replay.status();
        let replayed = replay
            .headers()
            .get("idempotency-replayed")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let payload = body_json(replay).await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        assert_eq!(replayed, expected);
        assert_eq!(payload["batch_id"], json!(id));
    }
    let mut changed = controlled.clone();
    changed["confirmed_overwrites"] = json!({});
    let conflict = app_http
        .clone()
        .oneshot(post_request(
            "/api/v1/maa/imports",
            "application/json",
            Bytes::from(changed.to_string()),
            Some(&cookie),
            None,
            Some(&key),
        ))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(
        body_json(conflict).await["code"],
        "idempotency_key_conflict"
    );
    if server.is_some() {
        assert_eq!(objects.gets.load(Ordering::SeqCst), 1);
    }
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM outbox_events WHERE event_type='maa.archive-import.completed.v1' AND aggregate_id=$1")
        .bind(id).fetch_one(&pool).await.unwrap(),1);

    let before = sqlx::query_as::<_, (Uuid, i32)>(
        "SELECT current_version_id,row_version FROM maa_scripts WHERE id=$1",
    )
    .bind(start)
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut for_rollback = scripts.clone();
    for_rollback[1]["name"] = json!("Rollback workflow");
    for_rollback[2]["name"] = json!("Rollback recovery");
    let duplicate_strategy = python_archive(&for_rollback, Some(strategy_manifest));
    let confirmation = json!({"target_applications":{(package.clone()):app},"confirmed_overwrites":{(start.to_string()):5,(end.to_string()):6}});
    let transaction_failure = app_http
        .clone()
        .oneshot(post_request(
            "/api/v1/maa/imports/upload",
            "application/zip",
            duplicate_strategy,
            Some(&cookie),
            Some(&confirmation),
            None,
        ))
        .await
        .unwrap();
    let status = transaction_failure.status();
    let payload = body_json(transaction_failure).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{payload}");
    assert_eq!(payload["code"], "archive_import_failed");
    let after = sqlx::query_as::<_, (Uuid, i32)>(
        "SELECT current_version_id,row_version FROM maa_scripts WHERE id=$1",
    )
    .bind(start)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(before, after);
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM maa_scripts WHERE application_id=$1 AND normalized_name IN ('rollback workflow','rollback recovery')")
        .bind(app).fetch_one(&pool).await.unwrap(),0);

    if let Some(server) = server {
        let broken_resource = format!("broken-{prefix}");
        let broken_template = format!(
            "data:image/png;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &broken_resource)
        );
        let broken_archive = python_archive(
            &[fixture_script(
                &package,
                Uuid::from_u128(15),
                "Do not publish",
                "module_process",
                json!({"action":"wait_image","template_base64":broken_template}),
            )],
            None,
        );
        objects.incorrect_head.store(true, Ordering::SeqCst);
        let failed = app_http
            .oneshot(post_request(
                "/api/v1/maa/imports/upload",
                "application/zip",
                broken_archive,
                Some(&cookie),
                None,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            body_json(failed).await["code"],
            "blob_upload_verification_failed"
        );
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM maa_scripts WHERE application_id=$1 AND normalized_name='do not publish'")
        .bind(app).fetch_one(&pool).await.unwrap(),0);
        let cleanup=sqlx::query_as::<_,(String,bool)>("SELECT b.status,j.available_at<=now() FROM blob_objects b JOIN gc_jobs j ON j.blob_id=b.id WHERE b.sha256=$1")
        .bind(hash(broken_resource.as_bytes())).fetch_one(&pool).await.unwrap();
        assert_eq!(cleanup, ("quarantined".to_owned(), true));
        server.abort();
    }
}

fn post_request(
    path: &str,
    content_type: &str,
    body: Bytes,
    cookie: Option<&str>,
    selection: Option<&Value>,
    key: Option<&str>,
) -> Request {
    let mut r = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, content_type)
        .header("x-al1s-csrf", "1");
    if let Some(cookie) = cookie {
        r = r.header(header::COOKIE, cookie);
    }
    if let Some(selection) = selection {
        r = r.header("x-al1s-import-selection", selection.to_string());
    }
    if let Some(key) = key {
        r = r.header("idempotency-key", key);
    }
    r.body(Body::from(body)).unwrap()
}
async fn body_json(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}
fn hash(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}

fn fixture_script(package: &str, id: Uuid, name: &str, kind: &str, step: Value) -> Value {
    let mut steps = vec![step];
    if kind == "module_start" {
        steps.push(json!({"action":"launch_app","package":package}));
    }
    json!({"source_script_id":id,"name":name,"package_name":package,"display_name":"Incoming archive",
        "document":{"version":2,"script_type":kind,"target":{"application_package":package},
        "cleanup_on_finish":kind=="module_end","steps":steps}})
}

fn python_archive(scripts: &[Value], strategy: Option<Value>) -> Bytes {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut child=Command::new(python).current_dir(FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-c","import json,sys; from al1s.maa.archive_writer import ExportScript,build_script_archive; v=json.loads(sys.stdin.buffer.read()); sys.stdout.buffer.write(build_script_archive([ExportScript(**s) for s in v['scripts']],strategy=v['strategy']))"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&json!({"scripts":scripts,"strategy":strategy})).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Bytes::from(output.stdout)
}

async fn object_get(State(objects): State<Arc<Objects>>, Path(key): Path<String>) -> Response {
    objects.gets.fetch_add(1, Ordering::SeqCst);
    let entries = objects.entries.lock().unwrap();
    entries.get(&key).map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        |(bytes, media)| ([(header::CONTENT_TYPE, media.as_str())], bytes.clone()).into_response(),
    )
}
async fn object_put(
    State(objects): State<Arc<Objects>>,
    Path(key): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let media = headers[header::CONTENT_TYPE].to_str().unwrap().to_owned();
    objects.puts.fetch_add(1, Ordering::SeqCst);
    objects.entries.lock().unwrap().insert(key, (body, media));
    if let Some(stop) = objects.cancel_on_put.lock().unwrap().take() {
        stop.cancel();
    }
    StatusCode::OK
}
async fn object_head(State(objects): State<Arc<Objects>>, Path(key): Path<String>) -> Response {
    let entries = objects.entries.lock().unwrap();
    entries.get(&key).map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        |(bytes, media)| {
            let len = bytes.len() + usize::from(objects.incorrect_head.load(Ordering::SeqCst));
            [
                (header::CONTENT_TYPE, media.as_str()),
                (header::CONTENT_LENGTH, len.to_string().as_str()),
            ]
            .into_response()
        },
    )
}
