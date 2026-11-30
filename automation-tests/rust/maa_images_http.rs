use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    body::Bytes,
    http::{Method, Request as HttpRequest},
    routing::put,
};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::maa_catalog::isolated_catalog_pool;

fn png(color: u8, frames: Option<u32>) -> Vec<u8> {
    let mut result = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut result, 8, 6);
        encoder.set_color(png::ColorType::Grayscale);
        if let Some(count) = frames {
            encoder.set_animated(count, 0).unwrap();
        }
        let mut output = encoder.write_header().unwrap();
        for index in 0..frames.unwrap_or(1) {
            output
                .write_image_data(&[color.wrapping_add(index as u8); 48])
                .unwrap();
        }
        output.finish().unwrap();
    }
    result
}

#[test]
fn png_validator_checks_dimensions_frames_integrity_and_pixels() {
    assert_eq!(maa_images::validate_png(&png(45, None)).unwrap(), (8, 6));
    assert_eq!(maa_images::validate_png(&png(45, Some(1))).unwrap(), (8, 6));
    let mut bad_crc = png(45, None);
    let payload = bad_crc
        .windows(4)
        .position(|window| window == b"IDAT")
        .unwrap()
        + 4;
    bad_crc[payload] ^= 1;
    let mut bad_metadata = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bad_metadata, 1, 1);
        encoder
            .add_text_chunk("test".into(), "sample".into())
            .unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[1]).unwrap();
        writer.finish().unwrap();
    }
    let text = bad_metadata
        .windows(4)
        .position(|chunk| chunk == b"tEXt")
        .unwrap()
        + 4;
    bad_metadata[text] ^= 1;
    let plain = png(45, None);
    for bytes in [
        b"not png".as_slice(),
        &plain[..plain.len() - 12],
        &bad_crc,
        &bad_metadata,
        &png(45, Some(2)),
    ] {
        assert!(matches!(
            maa_images::validate_png(bytes),
            Err(Error::Domain {
                code: "invalid_png",
                ..
            })
        ));
    }
    assert!(matches!(
        maa_images::validate_png(&[]),
        Err(Error::Domain {
            code: "invalid_image_size",
            ..
        })
    ));
    let mut large = Vec::new();
    let mut encoder = png::Encoder::new(&mut large, 8193, 1);
    encoder.set_color(png::ColorType::Grayscale);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&vec![0; 8193]).unwrap();
    writer.finish().unwrap();
    assert!(matches!(
        maa_images::validate_png(&large),
        Err(Error::Domain {
            code: "invalid_png",
            ..
        })
    ));
}

#[tokio::test]
async fn image_endpoints_enforce_session_csrf_and_shared_capacity() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://test@127.0.0.1:1/test")
        .unwrap();
    let storage = Storage::new(
        "http://127.0.0.1:1",
        "fixture".to_owned(),
        "fixture".to_owned(),
        "fixture".to_owned(),
        Duration::from_secs(1),
    )
    .unwrap();
    let admin = Arc::new(AdminSessions::new("fake-test-image-pass", false, vec![]));
    let app = maa_image_routes(
        pool.clone(),
        storage.clone(),
        admin.clone(),
        Arc::new(Semaphore::new(2)),
        TaskTracker::new(),
    )
    .layer(Extension(RequestId("fixture".parse().unwrap())));
    let id = Uuid::new_v4();
    let denied = app
        .clone()
        .oneshot(
            HttpRequest::builder()
                .uri(format!(
                    "/api/v1/maa/scripts/{id}/versions/{id}/images/{id}"
                ))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let csrf = app
        .oneshot(
            HttpRequest::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/maa/scripts/{id}/images"))
                .header(header::CONTENT_TYPE, "image/png")
                .body(axum::body::Body::from(png(1, None)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(csrf.status(), StatusCode::FORBIDDEN);
    let state = Context {
        pool,
        storage,
        admin,
        slots: Arc::new(Semaphore::new(2)),
        tasks: TaskTracker::new(),
    };
    let _hold = state.slots.clone().try_acquire_many_owned(2).unwrap();
    let req = HttpRequest::builder()
        .header(header::CONTENT_TYPE, "image/png")
        .body(axum::body::Body::empty())
        .unwrap();
    assert!(matches!(
        accept(state, id, req).await,
        Err(Error::Domain {
            code: "image_upload_busy",
            ..
        })
    ));
}

#[derive(Default)]
struct Objects {
    values: Mutex<HashMap<String, Bytes>>,
    corrupt: AtomicBool,
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn image_roundtrip_links_the_correct_version_and_rejects_corrupt_storage() {
    use sha2::{Digest, Sha256};

    let pool = isolated_catalog_pool().await;
    let [application, script, other, version, other_version] =
        std::array::from_fn(|_| Uuid::new_v4());
    let package = format!("com.example.image{}", application.simple());
    sqlx::query("INSERT INTO maa_applications(id,package_name,display_name,created_at,updated_at,row_version)
        VALUES ($1,$2,'Image fixture',now(),now(),1)").bind(application).bind(&package).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO maa_scripts(id,application_id,name,normalized_name,script_type,status,created_at,updated_at,row_version)
        VALUES ($1,$3,'PNG target','png target','module_process','validation_pending',now(),now(),1),
            ($2,$3,'PNG other','png other','module_process','validation_pending',now(),now(),1)")
        .bind(script).bind(other).bind(application).execute(&pool).await.unwrap();
    let doc = json!({"version":2,"script_type":"module_process","target":{"application_package":package},
        "cleanup_on_finish":false,"steps":[{"action":"wait","seconds":1}]});
    sqlx::query("INSERT INTO maa_script_versions(id,script_id,revision,schema_version,manifest_hash,manifest,created_at)
        VALUES ($1,$3,1,2,$5,$6,now()),($2,$4,1,2,$5,$6,now())")
        .bind(version).bind(other_version).bind(script).bind(other).bind(al1s_maa::manifest_hash(&doc)).bind(doc)
        .execute(&pool).await.unwrap();

    let objects = Arc::new(Objects::default());
    let (storage, server) = if let Some(storage) = crate::storage::seaweed_fixture("images").await {
        (storage, None)
    } else {
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let s3 = Router::new()
            .route(
                "/fixture/{*key}",
                put(object_put).get(object_get).head(object_head),
            )
            .with_state(objects.clone());
        let server = tokio::spawn(async move { axum::serve(listener, s3).await.unwrap() });
        let storage = Storage::new(
            &endpoint,
            "fixture".to_owned(),
            "fixture".to_owned(),
            "fixture".to_owned(),
            Duration::from_secs(6),
        )
        .unwrap();
        (storage, Some(server))
    };
    let admin = Arc::new(AdminSessions::new("fake-test-image-pass", false, vec![]));
    let tasks = TaskTracker::new();
    let app = maa_image_routes(
        pool.clone(),
        storage.clone(),
        admin.clone(),
        Arc::new(Semaphore::new(2)),
        tasks.clone(),
    )
    .merge(admin::router(admin))
    .layer(Extension(RequestId("fixture".parse().unwrap())));
    let login = app
        .clone()
        .oneshot(
            HttpRequest::builder()
                .method(Method::POST)
                .uri("/api/v1/auth/login")
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(
                    json!({"password":"fake-test-image-pass"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    // The grayscale values vary by fixture ID to keep this test's content independent of other cases.
    let mut encoder_output = Vec::new();
    {
        let encoder = png::Encoder::new(&mut encoder_output, 8, 6);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&application.as_bytes().repeat(3))
            .unwrap();
        writer.finish().unwrap();
    }
    let image = Bytes::from(encoder_output);
    let digest = format!("{:x}", Sha256::digest(&image));
    let first = app
        .clone()
        .oneshot(post_image(script, &cookie, image.clone()))
        .await
        .unwrap();
    let response_status = first.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(first.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(response_status, StatusCode::OK, "{body}");
    let blob = serde_json::from_value::<Uuid>(body["resource"]["$blob"].clone()).unwrap();
    assert_eq!(
        body,
        json!({"resource":{"$blob":blob,"sha256":digest,"size_bytes":image.len(),"media_type":"image/png"},"width":8,"height":6})
    );
    let replay = app
        .clone()
        .oneshot(post_image(script, &cookie, image.clone()))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay_body: Value =
        serde_json::from_slice(&to_bytes(replay.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(body, replay_body);
    let key = sqlx::query_scalar::<_, String>(
        "SELECT object_key FROM blob_objects WHERE sha256=$1 AND status='ready'",
    )
    .bind(&digest)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(key.starts_with("maa/editor/"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM gc_jobs WHERE blob_id=$1 AND status='pending'"
        )
        .bind(blob)
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    let underivable = app
        .clone()
        .oneshot(get_image(script, version, blob, &cookie))
        .await
        .unwrap();
    assert_eq!(underivable.status(), StatusCode::NOT_FOUND);
    sqlx::query("INSERT INTO maa_script_version_blobs(script_version_id,blob_id,json_pointer,resource_role,ordinal)
        VALUES ($1,$2,'/steps/0/template','template',0)").bind(version).bind(blob).execute(&pool).await.unwrap();
    for (wrong_script, wrong_version) in [(other, version), (script, other_version)] {
        assert_eq!(
            app.clone()
                .oneshot(get_image(wrong_script, wrong_version, blob, &cookie))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let preview = app
        .clone()
        .oneshot(get_image(script, version, blob, &cookie))
        .await
        .unwrap();
    assert_eq!(preview.status(), StatusCode::OK);
    assert_eq!(preview.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(preview.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(preview.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(
        to_bytes(preview.into_body(), maa_images::MAX_IMAGE_BYTES)
            .await
            .unwrap(),
        image
    );

    // Mutate only the object uploaded by this fixture. Metadata still describes its original digest.
    let mut wrong = image.to_vec();
    wrong[20] ^= 1;
    storage
        .put_and_head(&key, "image/png", wrong)
        .await
        .unwrap();
    let tampered = app
        .clone()
        .oneshot(get_image(script, version, blob, &cookie))
        .await
        .unwrap();
    assert_eq!(tampered.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        serde_json::from_slice::<Value>(&to_bytes(tampered.into_body(), 4096).await.unwrap())
            .unwrap()["code"],
        "image_checksum_mismatch"
    );
    if let Some(server) = server {
        objects.corrupt.store(true, Ordering::SeqCst);
        let broken = png(application.as_bytes()[0], Some(1));
        let digest = format!("{:x}", Sha256::digest(&broken));
        let rejected = app
            .oneshot(post_image(script, &cookie, Bytes::from(broken)))
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_GATEWAY);
        let pending=sqlx::query_as::<_,(String,bool)>("SELECT b.status,j.status='pending' FROM blob_objects b JOIN gc_jobs j ON j.blob_id=b.id WHERE b.sha256=$1")
            .bind(digest).fetch_one(&pool).await.unwrap();
        assert_eq!(pending, ("pending".to_owned(), true));
        server.abort();
    }
    tasks.close();
    tasks.wait().await;
}

fn post_image(script: Uuid, cookie: &str, body: Bytes) -> Request {
    HttpRequest::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/maa/scripts/{script}/images"))
        .header(header::COOKIE, cookie)
        .header("x-al1s-csrf", "1")
        .header(header::CONTENT_TYPE, "image/png")
        .body(axum::body::Body::from(body))
        .unwrap()
}

fn get_image(script: Uuid, version: Uuid, blob: Uuid, cookie: &str) -> Request {
    HttpRequest::builder()
        .uri(format!(
            "/api/v1/maa/scripts/{script}/versions/{version}/images/{blob}"
        ))
        .header(header::COOKIE, cookie)
        .body(axum::body::Body::empty())
        .unwrap()
}

async fn object_put(
    State(objects): State<Arc<Objects>>,
    Path(key): Path<String>,
    body: Bytes,
) -> StatusCode {
    objects.values.lock().unwrap().insert(key, body);
    StatusCode::OK
}

async fn object_get(State(objects): State<Arc<Objects>>, Path(key): Path<String>) -> Response {
    let values = objects.values.lock().unwrap();
    let Some(mut body) = values.get(&key).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if objects.corrupt.load(Ordering::SeqCst) {
        let mut altered = body.to_vec();
        altered[0] ^= 1;
        body = Bytes::from(altered);
    }
    ([(header::CONTENT_TYPE, "image/png")], body).into_response()
}

async fn object_head(State(objects): State<Arc<Objects>>, Path(key): Path<String>) -> Response {
    let values = objects.values.lock().unwrap();
    values.get(&key).map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        |body| {
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CONTENT_LENGTH, body.len().to_string().as_str()),
            ]
            .into_response()
        },
    )
}
