use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tower::ServiceExt;

use super::*;

fn fixture_storage(endpoint: &str) -> Storage {
    Storage::new(
        endpoint,
        "fixture".to_owned(),
        "fixture".to_owned(),
        "fixture".to_owned(),
        Duration::from_secs(3),
    )
    .unwrap()
}

fn router(pool: PgPool, storage: Storage) -> Router {
    router_with_slots(pool, storage, Arc::new(Semaphore::new(2)))
}

fn router_with_slots(pool: PgPool, storage: Storage, slots: Arc<Semaphore>) -> Router {
    let admin = Arc::new(AdminSessions::new("fixture-lineup-password", false, vec![]));
    let catalog = Arc::new(Catalog::load(&lineup::asset_directory()).unwrap());
    lineup_routes(
        pool,
        storage,
        admin.clone(),
        catalog,
        slots,
        TaskTracker::new(),
    )
    .merge(super::super::admin::router(admin))
    .layer(Extension(RequestId("lineup-fixture".parse().unwrap())))
}

async fn post_image(
    app: &Router,
    query: &str,
    cookie: Option<&str>,
    csrf: bool,
    mime: &str,
    body: Vec<u8>,
) -> Response {
    let mut request = Request::builder()
        .uri(format!("/api/v1/lineup/records{query}"))
        .method(Method::POST)
        .header(header::CONTENT_TYPE, mime);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    if csrf {
        request = request.header("x-al1s-csrf", "1");
    }
    app.clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

async fn cookie(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/login")
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"password":"fixture-lineup-password"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

async fn get(app: &Router, path: &str, cookie: Option<&str>) -> Response {
    let mut request = Request::builder().uri(path);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    app.clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}

async fn put_label(
    app: &Router,
    record: Uuid,
    route: &str,
    cookie: &str,
    csrf: bool,
    body: &Value,
) -> Response {
    let mut request = Request::put(format!("/api/v1/lineup/records/{record}/{route}"))
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json");
    if csrf {
        request = request.header("x-al1s-csrf", "1");
    }
    app.clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

fn source_catalog() -> Value {
    serde_json::from_slice(&std::fs::read(lineup::asset_directory().join("catalog.json")).unwrap())
        .unwrap()
}

#[tokio::test]
async fn catalog_exposes_only_the_original_public_fields_to_admin() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:1/fixture")
        .unwrap();
    let app = router(pool, fixture_storage("http://127.0.0.1:1"));
    for path in [
        "/api/v1/lineup/catalog",
        "/api/v1/lineup/terminals",
        "/api/v1/lineup/records/00000000-0000-0000-0000-000000000000/image",
        "/api/v1/lineup/records/00000000-0000-0000-0000-000000000000/portrait/10000",
    ] {
        assert_eq!(
            get(&app, path, None).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let cookie = cookie(&app).await;
    let response = get(&app, "/api/v1/lineup/catalog", Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let source = source_catalog();
    let expected: Vec<_> = source["students"].as_array().unwrap().iter()
        .map(|student| json!({"id": student["id"], "name": student["name"], "aliases": student["aliases"]}))
        .collect();
    assert_eq!(
        json_body(response).await,
        json!({"version": source["version"], "students": expected})
    );
}

#[tokio::test]
async fn upload_preserves_session_csrf_payload_checks_and_shared_capacity() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:1/fixture")
        .unwrap();
    let slots = Arc::new(Semaphore::new(2));
    let app = router_with_slots(pool, fixture_storage("http://127.0.0.1:1"), slots.clone());
    let response = post_image(&app, "", None, true, "image/png", Vec::new()).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let cookie = cookie(&app).await;
    let response = post_image(&app, "", Some(&cookie), false, "image/png", Vec::new()).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = post_image(&app, "", Some(&cookie), true, "image/webp", Vec::new()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await["code"], "lineup_image_type");
    let response = post_image(
        &app,
        &format!("?name={}", "a".repeat(161)),
        Some(&cookie),
        true,
        "image/png",
        Vec::new(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let hold = slots.try_acquire_many(2).unwrap();
    let response = post_image(&app, "", Some(&cookie), true, "image/png", Vec::new()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await["code"], "lineup_upload_busy");
    drop(hold);
    for body in [vec![], vec![0; MAX_IMAGE_BYTES + 1]] {
        let response = post_image(&app, "", Some(&cookie), true, "image/png", body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_body(response).await["code"], "lineup_image_size");
    }
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn terminal_readiness_and_portrait_routes_preserve_existing_scope() {
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let app = router(pool.clone(), fixture_storage("http://127.0.0.1:1"));
    let cookie = cookie(&app).await;
    let name = Uuid::new_v4().simple().to_string();
    let mut seeded = Vec::new();
    for (index, (kind, status, acceptance)) in [
        ("linux", "offline", "disabled"),
        ("linux", "online", "draining"),
        ("linux", "online", "accepting"),
        ("linux", "online", "accepting"),
        ("android", "online", "accepting"),
        ("linux", "online", "accepting"),
    ]
    .into_iter()
    .enumerate()
    {
        let terminal = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO terminals (id,installation_id,terminal_type,display_name,agent_version,
                    service_status,acceptance_status,row_version,deleted_at)
                    VALUES ($1,$2,$3,$4,'fixture',$5,$6,1,CASE WHEN $7 THEN now() ELSE NULL END)",
        )
        .bind(terminal)
        .bind(Uuid::new_v4())
        .bind(kind)
        .bind(format!("{name}-{index}"))
        .bind(status)
        .bind(acceptance)
        .bind(index == 5)
        .execute(&pool)
        .await
        .unwrap();
        seeded.push(terminal);
    }
    let profile = Uuid::new_v4();
    sqlx::query("INSERT INTO terminal_capability_profiles (id,terminal_id,revision,schema_version,
          protocol_version,agent_version,os_name,os_version,architecture,cpu_cores,memory_bytes,
          storage_available_bytes,low_resource,provider_keys,details,manifest_hash)
        VALUES ($1,$2,1,1,1,'fixture','linux','fixture','x86_64',4,2147483648,2147483648,false,$3,'{}',repeat('a',64))")
        .bind(profile).bind(seeded[3]).bind(json!([lineup::CAPABILITY]))
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE terminals SET current_capability_profile_id=$2 WHERE id=$1")
        .bind(seeded[3])
        .bind(profile)
        .execute(&pool)
        .await
        .unwrap();
    let response = get(&app, "/api/v1/lineup/terminals", Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let terminals = json_body(response).await;
    let rows: Vec<_> = terminals["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["display_name"].as_str().unwrap().starts_with(&name))
        .collect();
    assert_eq!(rows.len(), 4);
    for (index, reason) in [
        Some("终端离线"),
        Some("终端暂停接收任务"),
        Some("终端尚未安装阵容识别模型与资料"),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            *rows[index],
            json!({"terminal_id":seeded[index],
            "display_name":format!("{name}-{index}"), "available":reason.is_none(), "reason":reason})
        );
    }

    let record = Uuid::new_v4();
    let source = source_catalog();
    let student = &source["students"][0];
    let student_id = student["id"].as_i64().unwrap();
    let portrait = format!("/api/v1/lineup/records/{record}/portrait/{student_id}");
    let response = get(&app, &portrait, Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(response).await["code"], "lineup_not_found");
    let blob = Uuid::new_v4();
    sqlx::query("INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,ready_at,row_version)
        VALUES ($1,$2,1,'image/png',$3,'ready',now(),1)")
        .bind(blob).bind(format!("{name}{name}")).bind(format!("lineup/{name}.png"))
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO lineup_recognitions (id,blob_id,name,width,height,catalog_version,created_at,row_version)
        VALUES ($1,$2,'fixture',1,1,$3,now(),1)")
        .bind(record).bind(blob).bind(source["version"].as_str().unwrap()).execute(&pool).await.unwrap();
    let response = get(
        &app,
        &format!("/api/v1/lineup/records/{record}/portrait/-1"),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await["code"], "lineup_student_invalid");
    let response = get(&app, &portrait, Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/webp");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(
        json!(format!("{:x}", Sha256::digest(&body))),
        student["portrait_sha256"]
    );
}

#[path = "seaweed_fixture.rs"]
mod seaweed;

#[path = "lineup_records_http.rs"]
mod record_cases;

#[path = "lineup_submission_http.rs"]
mod submission_cases;

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn uploads_deduplicate_objects_and_leave_failed_staging_for_cleanup() {
    use std::{
        collections::HashMap,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct Objects {
        entries: Mutex<HashMap<String, Vec<u8>>>,
        corrupt_reads: AtomicBool,
    }
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let objects = Arc::new(Objects::default());
    let (storage, mock_task) = if let Some(storage) =
        seaweed::seaweed_fixture("lineup-upload").await
    {
        (storage, None)
    } else {
        let s3 = Router::new()
            .route(
                "/fixture/{*key}",
                axum::routing::put(
                    |State(objects): State<Arc<Objects>>,
                     Path(key): Path<String>,
                     body: axum::body::Bytes| async move {
                        objects.entries.lock().unwrap().insert(key, body.to_vec());
                        StatusCode::OK
                    },
                )
                .get(
                    |State(objects): State<Arc<Objects>>, Path(key): Path<String>| async move {
                        let Some(mut bytes) = objects.entries.lock().unwrap().get(&key).cloned()
                        else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        if objects.corrupt_reads.load(Ordering::Relaxed) {
                            bytes[0] ^= 1;
                        }
                        bytes.into_response()
                    },
                ),
            )
            .with_state(objects.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let storage = fixture_storage(&format!("http://{}", listener.local_addr().unwrap()));
        (
            storage,
            Some(tokio::spawn(async move {
                axum::serve(listener, s3).await.unwrap()
            })),
        )
    };
    let app = router(pool.clone(), storage);
    let cookie = cookie(&app).await;
    let nonce = Uuid::new_v4();
    let mut pixels = [0; 24];
    pixels[..16].copy_from_slice(nonce.as_bytes());
    let source = png_fixture(&pixels);
    let (first, second) = tokio::join!(
        post_image(
            &app,
            "?name=%20field-a%20",
            Some(&cookie),
            true,
            "image/png",
            source.clone()
        ),
        post_image(&app, "", Some(&cookie), true, "image/png", source.clone()),
    );
    assert_eq!(first.status(), StatusCode::CREATED);
    assert_eq!(second.status(), StatusCode::CREATED);
    let first = json_body(first).await;
    let second = json_body(second).await;
    assert_eq!(first["name"], "field-a");
    assert_eq!(second["name"], "战报图片");
    assert_ne!(first["id"], second["id"]);
    for record in [&first, &second] {
        assert_eq!(
            (record["width"].as_i64(), record["height"].as_i64()),
            (Some(4), Some(2))
        );
        assert_eq!(record["catalog_version"], source_catalog()["version"]);
        assert_eq!(record["row_version"], 1);
        assert_eq!(record["state"], "uploaded");
        assert_eq!(record["needs_attention"], false);
    }
    let ids: Vec<Uuid> = [&first, &second]
        .into_iter()
        .map(|record| record["id"].as_str().unwrap().parse().unwrap())
        .collect();
    let detail = get(
        &app,
        &format!("/api/v1/lineup/records/{}", ids[0]),
        Some(&cookie),
    )
    .await;
    assert_eq!(detail.status(), StatusCode::OK);
    assert_eq!(json_body(detail).await, first);
    let stored = sqlx::query_as::<_, (i64, i64)>(
        "SELECT count(*),count(DISTINCT blob_id) FROM lineup_recognitions WHERE id=ANY($1)",
    )
    .bind(&ids)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, (2, 1));
    let response = get(
        &app,
        &format!("/api/v1/lineup/records/{}/image", ids[0]),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .unwrap()
        .into_rgb8();
    assert_eq!(decoded.as_raw(), &pixels);

    verify_annotation_archive(&app, &pool, ids[0], &cookie, &bytes).await;

    if let Some(task) = mock_task {
        let staged_before = objects
            .entries
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        objects.corrupt_reads.store(true, Ordering::Relaxed);
        pixels[23] = 1;
        let name = format!("failed-{nonce}");
        let response = post_image(
            &app,
            &format!("?name={name}"),
            Some(&cookie),
            true,
            "image/png",
            png_fixture(&pixels),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_body(response).await["code"], "lineup_image_integrity");
        let key = objects
            .entries
            .lock()
            .unwrap()
            .keys()
            .find(|key| !staged_before.contains(key))
            .unwrap()
            .clone();
        let stage = sqlx::query_as::<_, (String, String)>("SELECT b.status,g.status FROM blob_objects b JOIN gc_jobs g ON g.blob_id=b.id WHERE b.object_key=$1")
            .bind(key).fetch_one(&pool).await.unwrap();
        assert_eq!(stage, ("pending".to_owned(), "pending".to_owned()));
        let count =
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM lineup_recognitions WHERE name=$1")
                .bind(name)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
        task.abort();
    }
}

async fn verify_annotation_archive(
    app: &Router,
    pool: &PgPool,
    record: Uuid,
    cookie: &str,
    image: &[u8],
) {
    use std::io::{Cursor, Read};
    let endpoint = format!("/api/v1/lineup/records/{record}/annotation");
    let export = format!("{endpoint}/export");
    let unauthorized = get(app, &endpoint, None).await;
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let response = get(app, &export, Some(cookie)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await["code"],
        "lineup_annotation_unsaved"
    );
    let mut labels = json!({"expected_version":0,"teams":{"attack":1},"slots":[{
        "side":"attack","index":0,"student_id":10000,"regions":[]
    }]});
    let response = put_label(app, record, "annotation", cookie, false, &labels).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = put_label(app, record, "annotation", cookie, true, &labels).await;
    assert_eq!(response.status(), StatusCode::OK);
    let detail = json_body(response).await;
    assert_eq!(detail["annotation"]["state"], "draft");
    assert_eq!(detail["annotation"]["version"], 1);
    assert_eq!(detail["row_version"], 2);
    assert!(detail["usable_result"].is_null());

    labels["expected_version"] = json!(1);
    labels["slots"][0]["regions"] = json!([{"kind":"portrait","box":[0,0,5,1]}]);
    let response = put_label(app, record, "annotation", cookie, true, &labels).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(response).await["code"],
        "lineup_annotation_invalid"
    );
    labels["slots"][0]["regions"][0]["box"] = json!([0, 0, 3, 2]);
    let responses = tokio::join!(
        put_label(app, record, "annotation", cookie, true, &labels),
        put_label(app, record, "annotation", cookie, true, &labels)
    );
    let (accepted, conflict) = if responses.0.status() == StatusCode::OK {
        responses
    } else {
        (responses.1, responses.0)
    };
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(
        json_body(conflict).await["code"],
        "lineup_annotation_conflict"
    );
    let saved = json_body(accepted).await;
    assert_eq!(saved["annotation"]["state"], "confirmed");
    assert_eq!(saved["annotation"]["version"], 2);
    assert_eq!(saved["row_version"], 3);
    assert_eq!(saved["usable_result"]["source"], "annotation");
    let stored: (bool, String, i32) = sqlx::query_as(
        "SELECT needs_attention,attention_reason,row_version FROM lineup_recognitions WHERE id=$1",
    )
    .bind(record)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(stored, (false, "none".to_owned(), 3));
    assert_eq!(
        json_body(get(app, &endpoint, Some(cookie)).await).await,
        saved
    );
    let response = get(
        app,
        &format!("{endpoint}?task_id={}", Uuid::new_v4()),
        Some(cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await["code"], "lineup_task_mismatch");
    let response = get(app, &export, Some(cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/zip");
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap(),
        format!("attachment; filename=\"annotation-{record}.zip\"")
    );
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    assert_eq!(zip.len(), 2);
    let mut saved_image = Vec::new();
    zip.by_name("image.png")
        .unwrap()
        .read_to_end(&mut saved_image)
        .unwrap();
    assert_eq!(saved_image, image);
    let mut manifest: Value =
        serde_json::from_reader(zip.by_name("annotation.json").unwrap()).unwrap();
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["name"], saved["name"]);
    assert_eq!(manifest["catalog_version"], saved["catalog_version"]);
    assert_eq!(
        manifest["image_sha256"],
        format!("{:x}", Sha256::digest(image))
    );
    let legacy_stamp = manifest["annotation"]["updated_at"].as_str().unwrap();
    assert!(legacy_stamp.contains(' ') && legacy_stamp.ends_with("+00:00"));
    manifest["annotation"]["updated_at"] = saved["annotation"]["updated_at"].clone();
    assert_eq!(manifest["annotation"], saved["annotation"]);
}

fn png_fixture(pixels: &[u8; 24]) -> Vec<u8> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 4, 2);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(pixels).unwrap();
    writer.finish().unwrap();
    png
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn original_image_only_returns_a_ready_verified_object() {
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let record = Uuid::new_v4();
    let blob = Uuid::new_v4();
    let mut png = Vec::new();
    {
        let mut pixels = [0; 18];
        pixels[..16].copy_from_slice(record.as_bytes());
        let mut encoder = png::Encoder::new(&mut png, 6, 1);
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&pixels).unwrap();
        writer.finish().unwrap();
    }
    let corrupted = vec![7; png.len()];
    let key = format!("lineup/{blob}.png");
    let (storage, mock) = if let Some(storage) = seaweed::seaweed_fixture("lineup").await {
        storage
            .put_and_head(&key, "image/png", png.clone())
            .await
            .unwrap();
        (storage, None)
    } else {
        let content = Arc::new(Mutex::new(png.clone()));
        let handler = {
            let content = content.clone();
            move || async move { content.lock().unwrap().clone() }
        };
        let object = Router::new().route(&format!("/fixture/{key}"), axum::routing::get(handler));
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let storage = fixture_storage(&format!("http://{}", socket.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(socket, object).await.unwrap() });
        (storage, Some((content, server)))
    };
    let app = router(pool.clone(), storage.clone());
    let cookie = cookie(&app).await;
    let path = format!("/api/v1/lineup/records/{record}/image");
    let response = get(&app, &path, Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(response).await["code"], "lineup_not_found");
    sqlx::query(
        "INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,row_version)
        VALUES ($1,$2,$3,'image/png',$4,'pending',1)",
    )
    .bind(blob)
    .bind(format!("{:x}", Sha256::digest(&png)))
    .bind(png.len() as i64)
    .bind(&key)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO lineup_recognitions (id,blob_id,name,width,height,catalog_version,created_at,row_version)
        VALUES ($1,$2,'fixture',6,1,$3,now(),1)")
        .bind(record).bind(blob).bind(source_catalog()["version"].as_str().unwrap())
        .execute(&pool).await.unwrap();
    let response = get(&app, &path, Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(response).await["code"], "lineup_image_not_found");
    sqlx::query("UPDATE blob_objects SET status='ready',ready_at=now() WHERE id=$1")
        .bind(blob)
        .execute(&pool)
        .await
        .unwrap();
    let response = get(&app, &path, Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        to_bytes(response.into_body(), 1024 * 1024).await.unwrap(),
        png
    );

    if let Some((content, _)) = &mock {
        *content.lock().unwrap() = corrupted;
    } else {
        storage
            .put_and_head(&key, "image/png", corrupted)
            .await
            .unwrap();
    }
    let response = get(&app, &path, Some(&cookie)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await["code"], "lineup_image_integrity");
    if let Some((_, server)) = mock {
        server.abort();
    }
}
