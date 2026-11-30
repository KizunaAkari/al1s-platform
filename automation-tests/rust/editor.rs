use std::time::Duration;

use axum::extract::Extension;
use axum::http::HeaderValue;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::{
    Error as WsError, Message as ClientMessage, client::IntoClientRequest,
};

use super::*;

#[test]
fn foreground_observation_accepts_only_android_package_names() {
    assert_eq!(
        foreground::package_name(br#"{"package_name":"com.example._Debug_2"}"#).as_deref(),
        Some("com.example._Debug_2")
    );
    for body in [
        "{}",
        "[]",
        r#"{"package_name":true}"#,
        r#"{"package_name":"com"}"#,
        r#"{"package_name":"com..demo"}"#,
        r#"{"package_name":"com.8demo"}"#,
        r#"{"package_name":"com.demo/action"}"#,
        r#"{"package_name":"com.样本"}"#,
    ] {
        assert!(
            foreground::package_name(body.as_bytes()).is_none(),
            "{body}"
        );
    }
}

#[test]
fn browser_relay_keeps_only_the_browser_scoped_capabilities() {
    let id = Uuid::new_v4();
    let token = "fixture-session-token-repeated-to-length";
    let base = format!("wss://terminal-fixture.invalid:9943/scrcpy/{token}");
    let config = editor::Config::new(
        "fixture-notification-key-at-least-32-bytes",
        "  WSS://TERMINAL-FIXTURE.INVALID:9943/ ",
        "",
    )
    .unwrap();
    let connection = Connection::from([
        ("transport".to_owned(), "scrcpy-managed-v1".to_owned()),
        ("scrcpy_version".to_owned(), "3.3.4".to_owned()),
        ("session_token".to_owned(), token.to_owned()),
        ("video_ws_url".to_owned(), format!("{base}/video")),
        ("control_ws_url".to_owned(), format!("{base}/control")),
        ("ocr_ws_url".to_owned(), format!("{base}/ocr")),
        ("app_icon_ws_url".to_owned(), format!("{base}/app-icon")),
    ]);
    editor::validate(&connection, id).unwrap();
    assert_eq!(
        config.channel_target(&connection, "ocr"),
        Some(format!("{base}/ocr").as_str())
    );
    let view = config.browser_connection(id, connection.clone());
    assert_eq!(
        view["video_ws_url"],
        format!("/api/v1/editor-sessions/{id}/channels/video")
    );
    for field in ["session_token", "ocr_ws_url", "app_icon_ws_url"] {
        assert!(!view.contains_key(field));
    }
    for bad_url in [
        format!("wss://fixture@terminal-fixture.invalid:9943/scrcpy/{token}/ocr"),
        format!("{base}/ocr?fixture=1"),
        format!("{base}/../{token}/ocr"),
        format!("wss://different-fixture.invalid:9943/scrcpy/{token}/ocr"),
    ] {
        let mut invalid = connection.clone();
        invalid.insert("ocr_ws_url".to_owned(), bad_url);
        assert!(editor::validate(&invalid, id).is_err());
    }
    assert!(!config.allows(&format!("{base}/video").replace(":9943", "")));
    assert!(!config.allows(&format!("{base}/video").replace("wss:", "ws:")));
}

#[test]
fn android_connection_cannot_change_editor_session_or_gain_a_capability_token() {
    let id = Uuid::new_v4();
    let mut connection = Connection::from([
        ("transport".to_owned(), "android-reverse-v1".to_owned()),
        ("scrcpy_version".to_owned(), "3.3.4".to_owned()),
    ]);
    for channel in UPLINKS {
        connection.insert(
            format!("{channel}_ws_url"),
            format!("/api/v1/editor-sessions/{id}/channels/{channel}"),
        );
    }
    editor::validate(&connection, id).unwrap();
    assert!(editor::validate(&connection, Uuid::new_v4()).is_err());
    connection.insert(
        "session_token".to_owned(),
        "fixture-editor-token".to_owned(),
    );
    assert!(editor::validate(&connection, id).is_err());
    for len in [0, 13, 14, 15, 31, 32, 33] {
        let frame = Bytes::from(vec![0; len]);
        assert_eq!(control_frame("control", &frame), matches!(len, 14 | 32));
        assert!(!control_frame("video", &frame));
    }
}

#[test]
fn ocr_result_is_bounded_by_text_count_and_unicode_characters() {
    assert!(ocr_texts(br#"{"texts":"bad"}"#).is_none());
    let mut values = vec![
        Value::String("测".repeat(1001)),
        Value::Bool(true),
        Value::Null,
    ];
    values.resize(204, Value::String("ok".into()));
    let strings = json!({"texts": values});
    let items = ocr_texts(&serde_json::to_vec(&strings).unwrap()).unwrap();
    assert_eq!(items.len(), 200);
    assert_eq!(items[0], "测".repeat(1000));
    assert_eq!(&items[1..3], ["True", "None"]);
}

#[tokio::test]
async fn reachability_pulses_rejects_input_and_drains_on_shutdown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, shutdown) = watch::channel(false);
    let (revoke, authority) = watch::channel(false);
    let web = Router::new().route(
        "/fixture",
        get(move |socket: WebSocketUpgrade| {
            let mut authority = authority.clone();
            let shutdown = shutdown.clone();
            async move {
                socket.on_upgrade(move |ws| {
                    reachability(ws, shutdown, async move {
                        let _ = authority.wait_for(|revoked| *revoked).await;
                    })
                })
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, web).await.unwrap() });
    let endpoint = format!("ws://{address}/fixture");
    let (mut rejected, _) = connect_async(&endpoint).await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), rejected.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        ClientMessage::Text("al1s-reachability-v1".into())
    );
    rejected
        .send(ClientMessage::Ping(Bytes::from_static(b"fixture")))
        .await
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), rejected.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        ClientMessage::Pong(Bytes::from_static(b"fixture"))
    );
    rejected
        .send(ClientMessage::Binary(Bytes::from_static(b"input")))
        .await
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(1), rejected.next()).await.unwrap().unwrap().unwrap(),
        ClientMessage::Close(Some(frame)) if u16::from(frame.code) == 1008
    ));
    let (mut revoked, _) = connect_async(&endpoint).await.unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(1), revoked.next()).await,
        Ok(Some(Ok(ClientMessage::Text(_))))
    ));
    revoke.send_replace(true);
    assert!(matches!(
        timeout(Duration::from_secs(1), revoked.next()).await.unwrap().unwrap().unwrap(),
        ClientMessage::Close(Some(frame)) if u16::from(frame.code) == 1008
    ));
    revoke.send_replace(false);
    let (mut active, _) = connect_async(&endpoint).await.unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(1), active.next()).await,
        Ok(Some(Ok(ClientMessage::Text(_))))
    ));
    stop.send_replace(true);
    assert!(matches!(
        timeout(Duration::from_secs(1), active.next()).await.unwrap().unwrap().unwrap(),
        ClientMessage::Close(Some(frame)) if u16::from(frame.code) == 1001
    ));
    server.abort();
}

#[tokio::test]
async fn editor_websocket_endpoints_reject_incorrect_authority_before_database_access() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_stop, shutdown) = watch::channel(false);
    let tasks = TaskTracker::new();
    let admin = Arc::new(AdminSessions::new("fixture-only-password", false, vec![]));
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:1/fixture")
        .unwrap();
    let config = editor::Config::new("fixture-notification-key-at-least-32-bytes", "", "").unwrap();
    let web = editor_routes(
        pool,
        config,
        admin,
        vec!["https://good-fixture.invalid".into()],
        shutdown,
        tasks.clone(),
    )
    .layer(Extension(RequestId(HeaderValue::from_static("fixture"))));
    let server = tokio::spawn(async move { axum::serve(listener, web).await.unwrap() });
    let id = Uuid::new_v4();
    for (route, add_origin) in [
        ("/api/v1/terminal/reachability".to_owned(), true),
        ("/api/v1/terminal/reachability".to_owned(), false),
        (
            format!("/api/v1/terminal/editor-sessions/{id}/uplink/control?instance_id={id}"),
            true,
        ),
        (
            format!("/api/v1/editor-sessions/{id}/channels/control"),
            true,
        ),
    ] {
        let mut req = format!("ws://{address}{route}")
            .into_client_request()
            .unwrap();
        if add_origin {
            req.headers_mut().insert(
                header::ORIGIN,
                HeaderValue::from_static("https://good-fixture.invalid"),
            );
        }
        let response = timeout(Duration::from_secs(1), connect_async(req))
            .await
            .unwrap();
        assert!(
            matches!(response, Err(WsError::Http(response)) if response.status() == StatusCode::FORBIDDEN)
        );
    }
    assert!(tasks.is_empty());
    server.abort();
}
