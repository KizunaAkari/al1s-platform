use std::path::Path;
use std::process::Command;

use axum::{
    Router,
    http::{HeaderMap, StatusCode, header},
    routing::post as route_post,
};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use uuid::Uuid;

use super::super::{Config, Message, repository::Delivery};
use super::{HttpFailure, discord_payload, endpoint, post, qq_body, qq_receipt, qq_target, smtp};
use crate::secret_cipher::SecretCipher;

const KEY: &str = "notification-fixture-key-at-least-32-bytes";

#[tokio::test]
async fn smtp_starttls_is_required_before_credentials_or_recipients() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut item = delivery(listener.local_addr().unwrap().port());
    item.settings["security"] = json!("starttls");
    item.settings["username"] = json!("fixture");
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut output) = socket.into_split();
        let mut input = BufReader::new(read).lines();
        output.write_all(b"220 fixture ESMTP\r\n").await.unwrap();
        assert_eq!(input.next_line().await.unwrap().unwrap(), "EHLO al1s.local");
        output.write_all(b"250 fixture\r\n").await.unwrap();
        assert!(input.next_line().await.unwrap().is_none());
    });
    let message = Message {
        delivery: &item,
        title: "fixture",
        body: "fixture".to_owned(),
        secret: Some("fixture".to_owned()),
        image: None,
    };
    assert_eq!(
        smtp::send(&message).await.unwrap_err().code,
        "smtp_feature_unsupported"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn smtp_cram_md5_still_uses_the_existing_legacy_authentication_wire() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let socket = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut item = delivery(socket.local_addr().unwrap().port());
    item.settings["username"] = json!("tim");
    let server = tokio::spawn(async move {
        let (peer, _) = socket.accept().await.unwrap();
        let (input, mut output) = peer.into_split();
        let mut lines = BufReader::new(input).lines();
        output.write_all(b"220 fixture ESMTP\r\n").await.unwrap();
        for _ in 0..2 {
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "EHLO al1s.local");
            output
                .write_all(b"250-fixture\r\n250 AUTH CRAM-MD5\r\n")
                .await
                .unwrap();
        }
        assert_eq!(lines.next_line().await.unwrap().unwrap(), "AUTH CRAM-MD5");
        let challenge = STANDARD.encode(b"<1896.697170952@postoffice.reston.mci.net>");
        output
            .write_all(format!("334 {challenge}\r\n").as_bytes())
            .await
            .unwrap();
        let reply = lines.next_line().await.unwrap().unwrap();
        assert_eq!(
            STANDARD.decode(reply).unwrap(),
            b"tim b913a602c7eda7a495b4e6e7334d3890"
        );
        output
            .write_all(b"235 authentication accepted\r\n")
            .await
            .unwrap();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            "MAIL FROM:<sender@example.invalid>"
        );
        output
            .write_all(b"550 fixture sender denied\r\n")
            .await
            .unwrap();
    });
    let message = Message {
        delivery: &item,
        title: "fixture",
        body: "fixture".to_owned(),
        secret: Some("tanstaaftanstaaf".to_owned()),
        image: None,
    };
    assert_eq!(
        smtp::send(&message).await.unwrap_err().code,
        "smtp_sender_rejected"
    );
    server.await.unwrap();
}

#[test]
fn rust_worker_decrypts_the_existing_python_fernet_envelope() {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let program = concat!(
        "import json,sys\n",
        "sys.path.insert(0,sys.argv[1])\n",
        "from al1s.secrets.security import FernetSecretCipher\n",
        "c=FernetSecretCipher(sys.argv[2]); print(json.dumps([c.key_id,c.encrypt('通知密钥-фигура-🧪')]))",
    );
    let output = Command::new(python)
        .args(["-I", "-B", "-X", "utf8", "-c", program])
        .arg(backend)
        .arg(KEY)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pair: Vec<String> = serde_json::from_slice(&output.stdout).unwrap();
    let cipher = SecretCipher::new(KEY).unwrap();
    assert_eq!(cipher.key_id, pair[0]);
    assert_eq!(
        cipher.decrypt(&pair[1], &pair[0]).unwrap(),
        "通知密钥-фигура-🧪"
    );
    assert!(cipher.decrypt(&pair[1], "another-key-id").is_err());
    let mut bytes = pair[1].clone().into_bytes();
    bytes[15] = if bytes[15] == b'A' { b'B' } else { b'A' };
    assert!(
        cipher
            .decrypt(&String::from_utf8(bytes).unwrap(), &pair[0])
            .is_err()
    );
}

#[test]
fn provider_shapes_preserve_qq_identity_and_discord_deduplication() {
    let (action, key, id) = qq_target("private:12345678").unwrap();
    assert_eq!((action, key, id), ("send_private_msg", "user_id", 12345678));
    assert_eq!(qq_target("group:12345678").unwrap().0, "send_group_msg");
    assert!(qq_target("private:9007199254740992").is_none());
    assert!(qq_target("group:001").is_none());
    assert!(endpoint("https://user:secret@example.invalid/", action).is_err());
    assert!(endpoint("https://example.invalid/?auth=test", action).is_err());
    assert_eq!(
        endpoint("https://example.invalid/api/", action)
            .unwrap()
            .path(),
        "/api/send_private_msg"
    );
    let payload = qq_body(
        key,
        id,
        "fixture",
        "conditional_skip",
        Some(b"\x89PNG\r\n\x1a\n"),
    )
    .unwrap();
    assert_eq!(
        payload["message"][1]["data"]["file"],
        "base64://iVBORw0KGgo="
    );
    assert!(qq_body(key, id, "fixture", "forward", Some(b"\x89PNG\r\n\x1a\n")).is_err());
    assert_eq!(
        qq_receipt(&json!({"status":"ok","retcode":0,"data":{"message_id":-25}})).unwrap(),
        "-25"
    );
    assert!(
        qq_receipt(&json!({"status":"ok","retcode":false,"data":{"message_id":"25"}})).is_err()
    );
    assert!(qq_receipt(&json!({"status":"ok","retcode":0,"data":{"message_id":"25e7"}})).is_err());
    let id = Uuid::from_u128(55);
    let discord = discord_payload("@everyone", id);
    assert_eq!(discord["allowed_mentions"], json!({"parse":[]}));
    assert_eq!(discord["enforce_nonce"], true);
    assert_eq!(discord["nonce"].as_str().unwrap().len(), 24);
    assert_eq!(
        discord_payload("different body", id)["nonce"],
        discord["nonce"]
    );
}

#[tokio::test]
async fn one_shot_credential_requests_refuse_redirects_and_bound_responses() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/redirect",
            route_post(|| async {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(header::LOCATION, "/echo")],
                )
            }),
        )
        .route(
            "/echo",
            route_post(|headers: HeaderMap| async move {
                assert_eq!(headers[header::AUTHORIZATION], "Bearer fixture");
                assert_eq!(headers[header::USER_AGENT], "AL1S/0.1");
                axum::Json(json!({"status":"ok","retcode":0,"data":{"message_id":"7"}}))
            }),
        )
        .route("/large", route_post(|| async { "x".repeat(65537) }))
        .route(
            "/limited",
            route_post(|| async { StatusCode::TOO_MANY_REQUESTS }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Config::new(KEY, "").unwrap().client;
    let url = |path: &str| format!("{endpoint}/{path}").parse().unwrap();
    let payload = json!({"text":"fixture"});
    assert_eq!(
        post(
            &client,
            url("redirect"),
            Some(("Bearer", "fixture")),
            &payload
        )
        .await,
        Err(HttpFailure::Http(false))
    );
    assert_eq!(
        post(&client, url("large"), None, &payload).await,
        Err(HttpFailure::Oversize)
    );
    assert_eq!(
        post(&client, url("limited"), None, &payload).await,
        Err(HttpFailure::Http(true))
    );
    let result = post(&client, url("echo"), Some(("Bearer", "fixture")), &payload)
        .await
        .unwrap();
    assert_eq!(qq_receipt(&result).unwrap(), "7");
    server.abort();
}

fn delivery(port: u16) -> Delivery {
    Delivery {
        id: Uuid::from_u128(12),
        version: 2,
        attempts: 1,
        kind: "smtp".to_owned(),
        notification_kind: "test".to_owned(),
        targets: vec!["recipient@example.invalid".to_owned()],
        template: "test.v1".to_owned(),
        payload: json!({}),
        settings: json!({"host":"127.0.0.1","port":port,"from_address":"sender@example.invalid","security":"plain",
                       "timeout_seconds":2}),
        bot: None,
        secret: None,
        secret_key: None,
        started_at: "2026-12-01T01:02:03Z".parse().unwrap(),
    }
}

#[tokio::test]
async fn smtp_dispatch_preserves_message_identity_and_recipient_error_classification() {
    for (reply, expect) in [
        ("250 accepted\r\n", None),
        ("450 retry\r\n", Some(true)),
        ("550 denied\r\n", Some(false)),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let job = delivery(listener.local_addr().unwrap().port());
        let expected_id = format!("<{}@al1s.local>", job.id);
        let observed_id = expected_id.clone();
        let fixture = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"220 fixture ESMTP\r\n").await.unwrap();
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "EHLO al1s.local");
            write.write_all(b"250 fixture\r\n").await.unwrap();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                "MAIL FROM:<sender@example.invalid>"
            );
            write.write_all(b"250 sender ok\r\n").await.unwrap();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                "RCPT TO:<recipient@example.invalid>"
            );
            write.write_all(reply.as_bytes()).await.unwrap();
            if expect.is_some() {
                return;
            }
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "DATA");
            write.write_all(b"354 send message\r\n").await.unwrap();
            let mut body = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line == "." {
                    break;
                }
                body.push(line);
            }
            assert!(
                body.iter()
                    .any(|line| line.eq_ignore_ascii_case(&format!("Message-ID: {observed_id}")))
            );
            assert!(body.iter().any(|line| line.contains("quoted-printable")));
            assert!(body.iter().all(|line| line.is_ascii()));
            write.write_all(b"250 message accepted\r\n").await.unwrap();
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "QUIT");
            // A failure after acceptance cannot schedule a second send.
            write.write_all(b"451 close failed\r\n").await.unwrap();
        });
        let message = Message {
            delivery: &job,
            title: "通知测试",
            body: "Unicode 正文".to_owned(),
            secret: None,
            image: None,
        };
        let result = smtp::send(&message).await;
        match expect {
            None => assert_eq!(result.unwrap(), expected_id),
            Some(retryable) => {
                let error = result.unwrap_err();
                assert_eq!(error.code, "smtp_recipient_rejected");
                assert_eq!(error.retryable, retryable);
            }
        }
        fixture.await.unwrap();
    }
}
