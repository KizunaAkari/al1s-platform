use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Extension, Json, Router,
    body::{Body, to_bytes},
    extract::Path,
    http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header},
    routing::{get, post},
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

use super::tests::{call, read};
use super::*;
use crate::http::{
    AdminSessions, RequestId, component_operation_routes, operations_routes,
    terminal_maintenance_routes,
};
use crate::storage::seaweed_fixture;
use crate::terminal_maintenance::epoch;

const PASSWORD: &str = "linux-maintenance-fixture-admin";
const TOKEN: &str = "linux-maintenance-loopback-credential";
const PACKAGE: &[u8] = b"synthetic-terminal-package-bytes";

#[test]
fn retained_python_command_hash_can_be_replayed_after_cutover() {
    let command: crate::terminal_maintenance::Command = serde_json::from_value(json!({
        "command_id":"00000000-0000-0000-0000-000000000001",
        "action":"upgrade_container",
        "release_id":"00000000-0000-0000-0000-000000000002",
        "expires_at":1796000000,
        "confirm_interrupt":true,
        "expected_boot_id":"boot-fixture",
        "expected_container_id":"container-fixture",
        "expected_container_started_at":"2026-11-30T14:00:00Z"
    }))
    .unwrap();
    assert!(command.valid(true));
    assert_eq!(
        command.request_hash(),
        "f412647a3e0bf9fbecb3ee1419c19af3ba58784429a27bf6ffe5e49614c9fde1"
    );
}

#[test]
fn host_configuration_does_not_accept_insecure_or_nonroot_origins() {
    let terminal = Uuid::new_v4();
    for invalid in [
        "http://test.invalid",
        "https://test.invalid/other",
        "https://user@test.invalid",
        "https://test.invalid/?q=1",
        "https://test.invalid/#fragment",
    ] {
        let env = json!({(terminal.to_string()): {"url":invalid,"token":TOKEN}}).to_string();
        assert!(TerminalMaintenance::connections(&env).is_err(), "{invalid}");
    }
    let env =
        json!({(terminal.to_string()): {"url":"https://test.invalid/","token":TOKEN}}).to_string();
    assert!(
        TerminalMaintenance::connections(&env)
            .unwrap()
            .contains_key(&terminal)
    );
}

#[tokio::test]
#[ignore = "requires isolated migrated PostgreSQL and SeaweedFS"]
async fn terminal_upgrade_uses_one_command_and_waits_for_heartbeat_after_host_success() {
    let options: PgConnectOptions = std::env::var("AL1S_TEST_DATABASE_URL")
        .unwrap()
        .replace("postgresql+psycopg://", "postgresql://")
        .parse()
        .unwrap();
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    assert_eq!(options.get_host(), "127.0.0.1");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .unwrap();
    let storage = seaweed_fixture("linux-maintenance")
        .await
        .expect("isolated SeaweedFS");
    let terminal = Uuid::new_v4();
    let profile = Uuid::new_v4();
    let release = Uuid::new_v4();
    let blob = Uuid::new_v4();
    let version = format!("2.0.{}", &release.simple().to_string()[..12]);
    let checksum = format!("{:x}", Sha256::digest(PACKAGE));
    let key = format!("fixture/{blob}");
    let image = format!("al1s-terminal:{version}");
    let image_id = format!("sha256:{}", "d".repeat(64));

    sqlx::query(
        "INSERT INTO terminals (id,installation_id,terminal_type,display_name,agent_version,
           service_status,acceptance_status,row_version,name_version,last_seen_at)
           VALUES ($1,$2,'linux','upgrade fixture','1.5.0','online','accepting',1,0,now())",
    )
    .bind(terminal)
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO terminal_capability_profiles
        (id,terminal_id,revision,schema_version,protocol_version,agent_version,os_name,os_version,
        architecture,cpu_cores,memory_bytes,storage_available_bytes,low_resource,provider_keys,details,manifest_hash)
        VALUES ($1,$2,1,1,1,'1.5.0','Linux','fixture','aarch64',2,0,0,false,'[]',$3,$4)")
        .bind(profile).bind(terminal).bind(json!({"maa":{"version":"4.9","execution_ready":true}}))
        .bind("a".repeat(64)).execute(&pool).await.unwrap();
    sqlx::query("UPDATE terminals SET current_capability_profile_id=$2 WHERE id=$1")
        .bind(terminal)
        .bind(profile)
        .execute(&pool)
        .await
        .unwrap();
    storage
        .put_object(&key, "application/x-tar", PACKAGE.to_vec())
        .await
        .unwrap();
    sqlx::query("INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,ready_at,row_version)
        VALUES ($1,$2,$3,'application/x-tar',$4,'ready',now(),1)")
        .bind(blob).bind(&checksum).bind(PACKAGE.len() as i64).bind(&key).execute(&pool).await.unwrap();
    let releases = Releases::new(pool.clone(), storage.clone());
    let input = json!({
        "release_id":release,"component":"linux-terminal","architecture":"arm64","version":version,
        "native_version":version,"compatible_from":"1","size_bytes":PACKAGE.len(),"sha256":checksum,
        "candidate_image":image,"expected_image_id":image_id,"maa_version":"5.0",
    });
    releases
        .create(serde_json::from_value(input).unwrap())
        .await
        .ok()
        .unwrap();
    sqlx::query(
        "UPDATE component_releases SET state='published',published_at=now(),blob_id=$1 WHERE id=$2",
    )
    .bind(blob)
    .bind(release)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO linux_releases (id,version,architecture,size_bytes,sha256,candidate_image,
        expected_image_id,state,created_at,published_at,blob_id,row_version)
        VALUES ($1,$2,'arm64',$3,$4,$5,$6,'published',now(),now(),$7,1)",
    )
    .bind(release)
    .bind(&version)
    .bind(PACKAGE.len() as i64)
    .bind(&checksum)
    .bind(&image)
    .bind(&image_id)
    .bind(blob)
    .execute(&pool)
    .await
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = InventoryHost::loopback_fixture(listener.local_addr().unwrap(), TOKEN);
    let terminals = TerminalMaintenance::new(
        pool.clone(),
        crate::linux_releases::LinuxReleases::new(pool.clone(), storage),
        [(terminal, host)].into(),
    );
    let service = Operations::new(
        pool.clone(),
        releases,
        terminals.clone(),
        None,
        "terminal-status-fallback-fixture",
    );
    let admin = Arc::new(AdminSessions::new(PASSWORD, false, vec![]));
    let app = component_operation_routes(admin.clone(), service.clone())
        .merge(terminal_maintenance_routes(
            admin.clone(),
            terminals.clone(),
        ))
        .merge(operations_routes(admin, std::path::PathBuf::new()))
        .layer(Extension(RequestId(HeaderValue::from_static(
            "linux-maintenance-fixture",
        ))));
    let data = Arc::new(Mutex::new(None::<Value>));
    let writes = Arc::new(AtomicUsize::new(0));
    let post_data = data.clone();
    let post_count = writes.clone();
    let fixture = Router::new()
        .route("/v1/health",get(|headers:HeaderMap| async move {
            assert_eq!(headers[header::AUTHORIZATION],format!("Bearer {TOKEN}"));
            Json(json!({"boot_id":"boot-fixture","container_id":"instance-fixture",
                "container_started_at":"2026-11-30T14:00:00Z","healthy":true}))
        }))
        .route("/v1/logs",get(||async {
            Json(json!({"observed_at":"2026-11-30T14:00:00Z","lines":["fixture line"]}))
        }))
        .route("/v1/commands",post(move |headers:HeaderMap,Json(body):Json<Value>|async move {
            assert_eq!(headers[header::AUTHORIZATION],format!("Bearer {TOKEN}"));
            assert_eq!(body["action"],"upgrade_container");
            assert_eq!(body["release_id"],json!(release));
            assert_eq!(body["expected_container_id"],"instance-fixture");
            assert_eq!(body["confirm_interrupt"],true);
            post_count.fetch_add(1,Ordering::SeqCst);
            let mut receipt = json!({
                "command_id":body["command_id"],"action":"upgrade_container","release_id":release,
                "expires_at":body["expires_at"],"state":"accepted","accepted_at":epoch(Utc::now()),
                "started_at":null,"error_code":null,"version":1,
            });
            *post_data.lock().unwrap() = Some(receipt.clone());
            receipt["started_at"] = json!(epoch(Utc::now()));
            Json(receipt)
        }))
        .route("/v1/commands/{id}",get(move |Path(id):Path<Uuid>|async move {
            let mut receipt = data.lock().unwrap().clone().unwrap();
            assert_eq!(receipt["command_id"],json!(id));
            receipt["state"] = json!("succeeded");
            receipt["started_at"] = json!(epoch(Utc::now()));
            receipt["version"] = json!(2);
            Json(receipt)
        }));
    let server = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });

    let login = call(
        &app,
        Method::POST,
        "/api/v1/auth/login",
        "",
        true,
        Some(json!({"password":PASSWORD})),
    )
    .await;
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let target = json!({"kind":"terminal","terminal_id":terminal});
    let preflight = read(
        call(
            &app,
            Method::POST,
            "/api/v1/components/preflight",
            cookie,
            true,
            Some(json!({"target":target,"release_id":release})),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(preflight["allowed"], true, "{preflight}");
    assert_eq!(preflight["expected_source"].as_str().unwrap().len(), 64);
    let body = json!({"component":"linux-terminal","target":target,"release_id":release,
        "expected_source":preflight["expected_source"],"idempotency_key":"linux-fixture"});
    let start = "/api/v1/components/upgrades";
    let operation = read(
        call(&app, Method::POST, start, cookie, true, Some(body.clone())).await,
        StatusCode::ACCEPTED,
    )
    .await;
    let id: Uuid = operation["operation_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(operation["stage"], "terminal_command_submitted");
    let replay = read(
        call(&app, Method::POST, start, cookie, true, Some(body)).await,
        StatusCode::ACCEPTED,
    )
    .await;
    assert_eq!(replay["operation_id"], json!(id));
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    let logs = format!("/api/v1/terminals/{terminal}/maintenance/logs");
    assert_eq!(
        call(&app, Method::GET, &logs, "", false, None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        read(
            call(&app, Method::GET, &logs, cookie, false, None).await,
            StatusCode::OK
        )
        .await["lines"],
        json!(["fixture line"])
    );

    let manifest_path = format!("/api/v1/terminal/host-upgrades/{terminal}/releases/{release}");
    let request = |path: &str, token: &str, range: Option<&str>| {
        let mut builder =
            Request::get(path).header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        builder.body(Body::empty()).unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(request(&manifest_path, "wrong", None))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let manifest = read(
        app.clone()
            .oneshot(request(&manifest_path, TOKEN, None))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
    assert_eq!(manifest["release_id"], json!(release));
    assert!(manifest.get("staging_cleanup_at").is_none());
    let content = app
        .clone()
        .oneshot(request(
            &format!("{manifest_path}/content"),
            TOKEN,
            Some("bytes=1-6"),
        ))
        .await
        .unwrap();
    assert_eq!(content.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        content.headers()[header::CONTENT_RANGE],
        format!("bytes 1-6/{}", PACKAGE.len())
    );
    assert_eq!(
        content.headers()[header::ETAG],
        format!("\"sha256:{checksum}\"")
    );
    assert_eq!(content.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(
        &to_bytes(content.into_body(), 64).await.unwrap()[..],
        &PACKAGE[1..=6]
    );

    let record = terminals.poll_command(terminal, id).await.ok().unwrap();
    assert_eq!(record.state, crate::terminal_maintenance::State::Succeeded);
    let snapshot = repository::get(&pool, id).await.ok().unwrap();
    assert_eq!(
        service
            .observe_terminal(&snapshot, terminal)
            .await
            .ok()
            .unwrap()
            .state,
        State::Verifying
    );
    sqlx::query("UPDATE terminals SET last_seen_at=now() WHERE id=$1")
        .bind(terminal)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        service
            .observe_terminal(&snapshot, terminal)
            .await
            .ok()
            .unwrap()
            .state,
        State::Verifying
    );
    sqlx::query("UPDATE terminal_capability_profiles SET details=$2 WHERE id=$1")
        .bind(profile)
        .bind(json!({"maa":{"version":"5.0","execution_ready":true}}))
        .execute(&pool)
        .await
        .unwrap();
    let receipt = service
        .observe_terminal(&snapshot, terminal)
        .await
        .ok()
        .unwrap();
    assert_eq!(receipt.state, State::Succeeded);
    assert!(receipt.proof);
    repository::settle(&pool, id, receipt, Some(snapshot.row_version))
        .await
        .ok()
        .unwrap();
    let endpoint = format!("/api/v1/components/operations/{id}");
    assert_eq!(
        read(
            call(&app, Method::GET, &endpoint, cookie, false, None).await,
            StatusCode::OK
        )
        .await["state"],
        "succeeded"
    );

    let audited = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM audit_logs WHERE target_id=$1 AND details->>'command_id'=$2",
    )
    .bind(terminal)
    .bind(id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audited, 3);
    server.abort();
    for (statement, value) in [
        ("DELETE FROM audit_logs WHERE target_id=$1", terminal),
        ("DELETE FROM component_operations WHERE id=$1", id),
        ("DELETE FROM maa_maintenance_commands WHERE id=$1", id),
        ("DELETE FROM linux_releases WHERE id=$1", release),
        ("DELETE FROM component_releases WHERE id=$1", release),
        ("DELETE FROM blob_objects WHERE id=$1", blob),
        (
            "UPDATE terminals SET current_capability_profile_id=NULL WHERE id=$1",
            terminal,
        ),
        (
            "DELETE FROM terminal_capability_profiles WHERE id=$1",
            profile,
        ),
        ("DELETE FROM terminals WHERE id=$1", terminal),
    ] {
        sqlx::query(statement)
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
    }
}
