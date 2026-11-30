use std::{sync::Mutex, time::Duration};

use axum::{body::Body, extract::State, http::Request as HttpRequest};
use tower::ServiceExt;

use super::*;

fn picture(format: ImageFormat, width: u32) -> Vec<u8> {
    let mut content = Cursor::new(Vec::new());
    image::RgbImage::from_pixel(width, 128, image::Rgb([18, 35, 56]))
        .write_to(&mut content, format)
        .unwrap();
    content.into_inner()
}

#[test]
fn appearance_uses_the_existing_upload_bounds_and_image_types() {
    for (format, content_type) in [
        (ImageFormat::Png, "image/png"),
        (ImageFormat::Jpeg, "image/jpeg"),
        (ImageFormat::WebP, "image/webp"),
    ] {
        assert_eq!(
            validate(&picture(format, 128), content_type),
            Ok(content_type)
        );
    }
    assert_eq!(
        validate(&picture(ImageFormat::Png, 127), "image/png"),
        Err("appearance_image_dimensions")
    );
    assert_eq!(
        validate(&picture(ImageFormat::Png, 128), "image/jpeg"),
        Err("appearance_image_type")
    );
    assert_eq!(
        validate(b"not a supported image", "image/png"),
        Err("appearance_image_invalid")
    );
    assert_eq!(validate(&[], "image/png"), Err("appearance_image_size"));
    let mut corrupted = picture(ImageFormat::Png, 128);
    let pos = corrupted
        .windows(4)
        .position(|window| window == b"IDAT")
        .unwrap()
        + 4;
    corrupted[pos] ^= 1;
    assert_eq!(
        validate(&corrupted, "image/png"),
        Err("appearance_image_invalid")
    );
}

#[tokio::test]
async fn background_is_public_but_writes_require_admin_and_csrf() {
    #[derive(Default)]
    struct Object(Mutex<Option<(header::HeaderValue, Vec<u8>)>>);
    let storage = crate::storage::seaweed_fixture("appearance").await;
    let (storage, server) = if let Some(storage) = storage {
        (storage, None)
    } else {
        let mock = Router::new()
            .route(
                "/appearance/platform/appearance/login-background",
                get(|State(object): State<Arc<Object>>| async move {
                    let state = object.0.lock().unwrap();
                    match &*state {
                        Some((media, body)) => {
                            ([(header::CONTENT_TYPE, media.clone())], body.clone()).into_response()
                        }
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                })
                .put(
                    |State(object): State<Arc<Object>>,
                     headers: axum::http::HeaderMap,
                     bytes: axum::body::Bytes| async move {
                        *object.0.lock().unwrap() =
                            Some((headers[header::CONTENT_TYPE].clone(), bytes.to_vec()));
                        StatusCode::OK
                    },
                ),
            )
            .with_state(Arc::new(Object::default()));
        let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let storage = Storage::new(
            &format!("http://{}", socket.local_addr().unwrap()),
            "appearance".to_owned(),
            "test".to_owned(),
            "test".to_owned(),
            Duration::from_secs(4),
        )
        .unwrap();
        (
            storage,
            Some(tokio::spawn(async move {
                axum::serve(socket, mock).await.unwrap()
            })),
        )
    };
    let admin = Arc::new(AdminSessions::new("appearance-fixture-only", false, vec![]));
    let app = super::super::operations_routes(admin.clone(), std::path::PathBuf::new())
        .merge(appearance_routes(storage.clone(), admin));
    let path = "/api/v1/appearance/login-background";
    let get = || HttpRequest::get(path).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(get()).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["detail"],
        "appearance_image_missing"
    );
    let login = app
        .clone()
        .oneshot(
            HttpRequest::post("/api/v1/auth/login")
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"password":"appearance-fixture-only"}"#))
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
        .unwrap();
    let png = picture(ImageFormat::Png, 128);
    let response = app
        .clone()
        .oneshot(
            HttpRequest::put(path)
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(png.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .clone()
        .oneshot(
            HttpRequest::put(path)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(png.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(
            HttpRequest::put(path)
                .header(header::COOKIE, cookie)
                .header("x-al1s-csrf", "1")
                .header(header::CONTENT_TYPE, "IMAGE/PNG; charset=binary")
                .body(Body::from(png.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = app.clone().oneshot(get()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(
        to_bytes(response.into_body(), MAX_BYTES).await.unwrap(),
        png
    );
    storage
        .put_object(BACKGROUND, "application/octet-stream", vec![0])
        .await
        .unwrap();
    let response = app.oneshot(get()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    if let Some(server) = server {
        server.abort();
    }
}
