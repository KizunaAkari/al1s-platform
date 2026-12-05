use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tower::ServiceExt;

use crate::retained_logs::{
    Bot, Filter, Level, LocalLog, LogPage, LogScope, RetainedWriter, SCAN_BYTES, Source, read_page,
    run_receiver,
};

#[test]
fn qq_runtime_log_levels_follow_explicit_severity() {
    let scratch = Fixture::new();
    let now = Utc::now();
    let mut writer = RetainedWriter::open(scratch.0.clone()).unwrap();
    for body in [
        "[2026-12-04T09:20:02Z INFO  pmhq::pipe_channel] [DLL] Initialization complete",
        "[2026-12-04T09:20:02Z ERROR pmhq::pipe_channel] [DLL] Initialization failed",
        "(node:11) ExperimentalWarning: SQLite is an experimental feature",
        "[PMHQ-INIT] Step 0: Not main process (PID 339), skipping. cmdline: /proc/self/exe --type=utility",
    ] {
        writer.receive(datagram(now, "al1s/al1s-bot-qq", body).as_bytes(), now).unwrap();
    }
    writer.flush_and_close().unwrap();
    let page = read_page(&scratch.0, LogScope::Bot(Bot::Qq), Source::Bot, Filter::All, now).unwrap();
    for (needle, expected) in [(" INFO ", Level::Info), (" ERROR ", Level::Error),
                               ("ExperimentalWarning", Level::Warning), ("Not main process", Level::Info)] {
        assert_eq!(page.items.iter().find(|entry| entry.message.contains(needle)).unwrap().level, expected);
    }
}

#[tokio::test]
async fn administrator_reads_bot_and_platform_logs_with_the_ops_route_absent() {
    use crate::http::{AdminSessions, operations_routes};
    let scratch = Fixture::new();
    let now = Utc::now();
    let mut writer = RetainedWriter::open(scratch.0.join("store")).unwrap();
    for (tag, message) in [
        ("al1s/al1s-bot-qq", "[warning] qq only"),
        ("al1s/al1s-bot-discord", "[error] discord only"),
        ("al1s/al1s-platform-db", "[warning] database"),
    ] {
        writer
            .receive(datagram(now, tag, message).as_bytes(), now)
            .unwrap();
    }
    writer.flush_and_close().unwrap();
    let admin = Arc::new(AdminSessions::new("fixture-password", true, vec![]));
    let router = operations_routes(admin.clone(), scratch.0.join("store"));
    let address = "/api/v1/bots/containers/qq/logs?source=bot";
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/bots/containers/qq/logs?source=invalid&source=bot")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let login = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-al1s-csrf", "1")
        .body(Body::from(r#"{"password":"fixture-password"}"#))
        .unwrap();
    let response = router.clone().oneshot(login).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("Secure"));
    let cookie = cookie.split(';').next().unwrap();

    for (uri, expected, source) in [
        (address, "[warning] qq only", Source::Bot),
        (
            "/api/v1/bots/containers/qq/logs?source=invalid&source=bot",
            "[warning] qq only",
            Source::Bot,
        ),
        (
            "/api/v1/bots/containers/discord/logs?source=bot",
            "[error] discord only",
            Source::Bot,
        ),
        (
            "/api/v1/system/maintenance/logs?source=postgres",
            "[warning] database",
            Source::Postgres,
        ),
    ] {
        let req = Request::builder()
            .uri(uri)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = to_bytes(response.into_body(), 50_000).await.unwrap();
        let logs: LogPage = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(logs.items.len(), 1);
        assert_eq!(logs.items[0].source, source);
        assert_eq!(logs.items[0].message, expected);
    }
    let invalid = Request::builder()
        .uri("/api/v1/bots/containers/qq/logs?source=postgres")
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.oneshot(invalid).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let missing = operations_routes(admin, scratch.0.join("missing"));
    let request = Request::builder()
        .uri(address)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    let response = missing.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        json!({"code":"bot_logs_unavailable"})
    );
    for record in fs::read_dir(scratch.0.join("store")).unwrap() {
        fs::remove_file(record.unwrap().path()).unwrap();
    }
    fs::remove_dir(scratch.0.join("store")).unwrap();
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        loop {
            let path = base.join(format!(
                "al1s-logs-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create isolated log fixture: {err}"),
            }
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(entries) = fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let _ = fs::remove_dir(&self.0);
    }
}

fn instant() -> DateTime<Utc> {
    "2026-11-30T12:30:00Z".parse().unwrap()
}

fn datagram(time: DateTime<Utc>, tag: &str, message: &str) -> String {
    format!("<27>1 {} - {tag} - - - {message}", time.to_rfc3339())
}

fn record(time: DateTime<Utc>, tag: &str, message: &str) -> String {
    json!({
        "occurred_at": time.to_rfc3339(),
        "syslog_b64": STANDARD.encode(datagram(time, tag, message)),
    })
    .to_string()
}

fn python_page(directory: &Path, bot: &str, source: &str, filter: &str) -> LogPage {
    let interpreter = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let legacy = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../al1s/bots/retained_logs.py");
    let result = Command::new(interpreter)
        .args([
            "-I", "-B", "-X", "utf8", "-c",
            "from datetime import datetime; from pathlib import Path; import json,runpy,sys; \
             reader=runpy.run_path(sys.argv[1])['query_logs']; \
             print(json.dumps(reader(Path(sys.argv[2]), *sys.argv[3:6], now=datetime.fromisoformat(sys.argv[6]))))",
        ])
        .arg(legacy)
        .arg(directory)
        .args([bot, source, filter, &instant().to_rfc3339()])
        .output()
        .expect("run existing Python reference");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).expect("legacy LogPage")
}

#[test]
fn matches_python_for_severity_filters_secrets_and_cutoff() {
    let scratch = Fixture::new();
    let now = instant();
    let mut newest = fs::File::create(scratch.0.join("2026113012.jsonl")).unwrap();
    for (tag, body) in [
        (
            "al1s/al1s-bot-qq",
            r#"{"level":"info","tokens":["fixture-token"],"nested":{"secret":"fixture-hidden"},"status_code":502}"#,
        ),
        ("al1s/al1s-bot-discord", "[warning] discord-only"),
        ("al1s/al1s-platform-app", "[info] network disconnected"),
        (
            "al1s/al1s-platform-gateway",
            "2026/11/30 12:00:00 [notice] 1#1: worker process exited",
        ),
        (
            "al1s/al1s-platform-ops",
            "Authorization: Bearer fixture-credential",
        ),
        (
            "al1s/al1s-platform-ops",
            "url=https://fixture:fixture-password@localhost/?key=fixture-query",
        ),
        (
            "al1s/al1s-platform-ops",
            "cookie = 'fixture cookie with spaces'",
        ),
        ("unrelated-service", "[error] excluded from all"),
    ] {
        writeln!(newest, "{}", record(now, tag, body)).unwrap();
    }
    writeln!(
        newest,
        "bad record\n{}",
        record(now, "al1s/al1s-platform-app", &"界".repeat(501))
    )
    .unwrap();
    writeln!(
        newest,
        "{}",
        record(now + Duration::seconds(1), "al1s/al1s-bot-qq", "future")
    )
    .unwrap();
    drop(newest);

    let cutoff = now - Duration::days(7);
    let mut boundary =
        fs::File::create(scratch.0.join(cutoff.format("%Y%m%d%H.jsonl").to_string())).unwrap();
    writeln!(
        boundary,
        "{}",
        record(cutoff, "al1s/al1s-bot-qq", "boundary")
    )
    .unwrap();
    writeln!(
        boundary,
        "{}",
        record(cutoff - Duration::seconds(1), "al1s/al1s-bot-qq", "expired")
    )
    .unwrap();
    drop(boundary);

    for (alias, bot) in [("qq", Bot::Qq), ("discord", Bot::Discord)] {
        for (source_name, source) in [
            ("all", Source::All),
            ("bot", Source::Bot),
            ("gateway", Source::Gateway),
            ("ops", Source::Ops),
        ] {
            for (level_name, level) in [("all", Filter::All), ("important", Filter::Important)] {
                let actual = read_page(&scratch.0, LogScope::Bot(bot), source, level, now).unwrap();
                let expected = python_page(&scratch.0, alias, source_name, level_name);
                assert_eq!(actual, expected, "{alias} {source_name} {level_name}");
                assert!(
                    !serde_json::to_string(&actual)
                        .unwrap()
                        .contains("fixture-credential")
                );
            }
        }
    }
}

#[test]
fn matches_python_at_quick_tail_and_eight_mib_boundary() {
    let scratch = Fixture::new();
    let now = instant();
    let tag = "al1s/al1s-bot-qq";
    let mut data = fs::File::create(scratch.0.join("2026113012.jsonl")).unwrap();
    // Include a valid record at the clipped boundary and one across the quick read.
    writeln!(data, "{}", record(now, tag, &"A".repeat(2_048))).unwrap();
    let padding = vec![b'x'; SCAN_BYTES - 65_536 - 100];
    data.write_all(&padding).unwrap();
    data.write_all(b"\n").unwrap();
    writeln!(data, "{}", record(now, tag, "before-tail")).unwrap();
    // A valid large datagram crosses at least one scan chunk boundary.
    writeln!(data, "{}", record(now, tag, &"C".repeat(60 * 1024))).unwrap();
    writeln!(data, "{}", record(now, tag, &"B".repeat(1_500))).unwrap();
    data.write_all(&vec![b'x'; 65_000]).unwrap();
    data.write_all(b"\n").unwrap();
    writeln!(data, "{}", record(now, tag, "newest")).unwrap();
    drop(data);

    let actual = read_page(
        &scratch.0,
        LogScope::Bot(Bot::Qq),
        Source::All,
        Filter::All,
        now,
    )
    .unwrap();
    let expected = python_page(&scratch.0, "qq", "all", "all");
    assert_eq!(actual, expected);
    assert!(actual.scan_limited);
    assert_eq!(actual.items.len(), 4);
}

#[test]
fn latest_hundred_keep_legacy_order_and_report_limit() {
    let scratch = Fixture::new();
    let now = instant();
    let path = scratch.0.join("2026113012.jsonl");
    let mut segment = fs::File::create(&path).unwrap();
    for n in 0..300 {
        writeln!(
            segment,
            "{}",
            record(
                now,
                "al1s/al1s-bot-qq",
                &format!("[info] {n} {}", "x".repeat(180))
            )
        )
        .unwrap();
    }
    drop(segment);
    let before = fs::read(&path).unwrap();
    let actual = read_page(
        &scratch.0,
        LogScope::Bot(Bot::Qq),
        Source::All,
        Filter::All,
        now,
    )
    .unwrap();
    assert_eq!(actual, python_page(&scratch.0, "qq", "all", "all"));
    assert!(actual.scan_limited);
    assert!(actual.items[0].message.starts_with("[info] 299 "));
    assert_eq!(actual.items.len(), 100);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn writer_rotates_prunes_and_uses_the_same_schema_for_app_and_udp() {
    let scratch = Fixture::new();
    let now = instant();
    let cutoff = now - Duration::days(7);
    let mut writer = RetainedWriter::open(scratch.0.clone()).unwrap();
    for at in [
        cutoff - Duration::hours(1),
        cutoff - Duration::seconds(1),
        cutoff,
    ] {
        writer
            .receive(datagram(at, "al1s/al1s-bot-qq", "boundary").as_bytes(), at)
            .unwrap();
    }
    let app_body = "[error] Authorization: Bearer fixture-credential";
    writer
        .log(
            LocalLog {
                occurred_at: now,
                level: Level::Error,
                message: app_body.into(),
            },
            now,
        )
        .unwrap();
    writer
        .receive(
            datagram(now, "al1s/al1s-platform-app", app_body).as_bytes(),
            now,
        )
        .unwrap();
    writer
        .receive(
            datagram(now, "al1s/al1s-platform-db", "[warning] database").as_bytes(),
            now,
        )
        .unwrap();
    writer.prune(now).unwrap();
    writer.flush_and_close().unwrap();
    let names: Vec<_> = fs::read_dir(&scratch.0)
        .unwrap()
        .map(|s| s.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 2);
    let data = fs::read_to_string(scratch.0.join("2026113012.jsonl")).unwrap();
    for item in data.lines() {
        let v: serde_json::Value = serde_json::from_str(item).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 2);
        assert!(v.get("occurred_at").is_some() && v.get("syslog_b64").is_some());
    }
    let page = read_page(
        &scratch.0,
        LogScope::Platform,
        Source::Backend,
        Filter::All,
        now,
    )
    .unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0], page.items[1]);
    assert!(!page.items[0].message.contains("fixture-credential"));
    let all = read_page(
        &scratch.0,
        LogScope::Platform,
        Source::All,
        Filter::All,
        now,
    )
    .unwrap();
    assert_eq!(all.items.len(), 4);
}

#[tokio::test]
async fn receiver_accepts_udp_and_flushes_accepted_app_events_on_shutdown() {
    let scratch = Fixture::new();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let writer = RetainedWriter::open(scratch.0.clone()).unwrap();
    let (events, rx) = mpsc::channel(4);
    let (stop, signal) = watch::channel(false);
    let receiver = tokio::spawn(run_receiver(socket, writer, rx, signal));
    sender
        .send_to(
            datagram(Utc::now(), "al1s/al1s-bot-qq", "[warning] accepted UDP").as_bytes(),
            addr,
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let page = read_page(
                &scratch.0,
                LogScope::Bot(Bot::Qq),
                Source::Bot,
                Filter::All,
                Utc::now(),
            )
            .unwrap();
            if page
                .items
                .iter()
                .any(|entry| entry.message.contains("accepted UDP"))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("UDP reached retained volume");
    events
        .send(LocalLog {
            occurred_at: Utc::now(),
            level: Level::Info,
            message: "[info] queued app event".into(),
        })
        .await
        .unwrap();
    stop.send(true).unwrap();
    receiver.await.unwrap().unwrap();
    let page = read_page(
        &scratch.0,
        LogScope::Platform,
        Source::Backend,
        Filter::All,
        Utc::now(),
    )
    .unwrap();
    assert_eq!(page.items[0].message, "[info] queued app event");
}
