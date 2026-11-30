use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use super::*;

#[test]
fn terminal_storage_hysteresis_preserves_boundaries_and_large_capacity() {
    for (available, previous, expected) in [
        (19, false, true),
        (20, false, false),
        (24, true, true),
        (25, true, false),
    ] {
        let storage = Storage {
            directory: "/data".into(),
            total_bytes: 100,
            used_bytes: 100 - available,
            available_bytes: available,
        };
        assert!(storage.valid());
        assert_eq!(storage.low(previous), expected);
    }
    let mut storage = Storage {
        directory: "/data".into(),
        total_bytes: i64::MAX,
        used_bytes: i64::MAX - 42,
        available_bytes: 42,
    };
    assert!(storage.valid());
    assert!(storage.low(false));
    storage.available_bytes = 43;
    assert!(!storage.valid());
}

#[tokio::test]
async fn rust_issues_a_credential_readable_by_the_python_release() {
    let (secret, digest) = new_secret().await.unwrap();
    assert_eq!(secret.len(), 43);
    assert!(crate::credentials::verify_secret(&secret, &digest));
    assert!(!crate::credentials::verify_secret(
        "unrelated-fixture",
        &digest
    ));
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut child = Command::new(python)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args([
            "-c",
            r#"
import json, sys
from al1s.secrets.digests import SecretDigester
secret, digest = json.load(sys.stdin)
assert SecretDigester().verify(secret, digest)
"#,
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&(secret, digest)).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[ignore = "requires an isolated Alembic-migrated al1s_execution_test database"]
async fn registry_consumes_grants_once_and_preserves_terminal_lifecycle_events() {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    let url = std::env::var("AL1S_TEST_DATABASE_URL")
        .expect("configure the isolated al1s_execution_test PostgreSQL database");
    let options: PgConnectOptions = url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse()
        .unwrap_or_else(|_| panic!("invalid terminal fixture database URL"));
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap_or_else(|_| panic!("cannot reach the isolated terminal database"));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT version_num FROM public.alembic_version")
            .fetch_all(&pool)
            .await
            .unwrap()
            .len(),
        1
    );
    let store = Store::new(pool.clone());
    let installation = Uuid::new_v4();
    let correlation = Uuid::new_v4();
    let issue = || async {
        let grant = store
            .issue_grant(
                serde_json::from_value(json!({
                    "allowed_terminal_type":"android", "ttl_seconds":900
                }))
                .unwrap(),
                correlation,
            )
            .await
            .unwrap();
        serde_json::to_value(grant).unwrap()["registration_code"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let registration = |code: &str, name: &str| {
        serde_json::from_value(json!({
            "registration_code":code, "installation_id":installation,
            "terminal_type":"android", "display_name":name, "agent_version":"fixture",
        }))
        .unwrap()
    };
    let code = issue().await;
    let (first, second) = tokio::join!(
        store.register(registration(&code, "fixture"), correlation),
        store.register(registration(&code, "fixture"), correlation),
    );
    let issued = match (first, second) {
        (Ok(issued), Err(Error::Conflict("registration_code_consumed", _)))
        | (Err(Error::Conflict("registration_code_consumed", _)), Ok(issued)) => issued,
        _ => panic!("a grant must have exactly one successful consumer"),
    };
    let issued = serde_json::to_value(issued).unwrap();
    let terminal: Uuid = serde_json::from_value(issued["terminal"]["terminal_id"].clone()).unwrap();
    let target = &issued["target_device"];
    assert_eq!(target["mode"], "standalone");
    assert_eq!(target["managing_terminal_id"], terminal.to_string());
    let requested =
        serde_json::to_value(store.request_setup(terminal, false).await.unwrap()).unwrap();
    let manual = serde_json::to_value(store.request_setup(terminal, true).await.unwrap()).unwrap();
    assert_eq!(requested, manual);
    let check: Uuid = serde_json::from_value(requested["request_id"].clone()).unwrap();
    let instance = Uuid::new_v4();
    assert!(store.claim_setup(terminal, check, instance).await.is_ok());
    assert!(matches!(
        store.claim_setup(terminal, check, Uuid::new_v4()).await,
        Err(Error::Conflict("setup_check_busy", _))
    ));
    let facts = || {
        serde_json::from_value(json!({
            "secure_lock":false,"provider_ready":true,"battery_exempt":true,
            "notifications_allowed":true,"wireless_recovery_enabled":false,
        }))
        .unwrap()
    };
    let completed = serde_json::to_value(
        store
            .complete_setup(terminal, check, instance, facts())
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        completed,
        serde_json::to_value(
            store
                .complete_setup(terminal, check, instance, facts())
                .await
                .unwrap()
        )
        .unwrap()
    );
    assert!(
        store
            .request_setup(terminal, false)
            .await
            .unwrap()
            .is_none()
    );
    let first_bearer = format!("Bearer {}", issued["credential"].as_str().unwrap());
    assert_eq!(store.identity(&first_bearer).await.unwrap().row_version, 1);
    store
        .rename(terminal, 0, "Operator name", correlation)
        .await
        .unwrap();
    let refresh = serde_json::to_value(
        store
            .register(registration(&issue().await, "agent rename"), correlation)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(refresh["terminal"]["display_name"], "Operator name");
    assert_eq!(refresh["target_device"]["device_id"], target["device_id"]);
    assert!(matches!(
        store.identity(&first_bearer).await,
        Err(Error::Authentication(_, _))
    ));
    let second_bearer = format!("Bearer {}", refresh["credential"].as_str().unwrap());
    let heartbeat = |available: i64, version: i32| {
        serde_json::from_value(json!({
        "expected_version":version,"service_status":"online","acceptance_status":"draining","agent_version":"fixture",
        "storage":{"directory":"/data","total_bytes":100,"used_bytes":100-available,"available_bytes":available},
    })).unwrap()
    };
    assert!(matches!(
        store
            .heartbeat(terminal, &second_bearer, heartbeat(18, 10000), correlation)
            .await,
        Err(Error::Conflict("stale_terminal", _))
    ));
    for available in [19, 24, 25, 19] {
        let result = store
            .heartbeat(
                terminal,
                &second_bearer,
                heartbeat(available, 1),
                correlation,
            )
            .await
            .unwrap();
        assert_eq!(result.storage.unwrap().available_bytes, available);
    }
    let low_count = sqlx::query_scalar::<_,i64>(
        "SELECT count(*) FROM outbox_events WHERE aggregate_id=$1 AND event_type='terminal.storage_low.v1'",
    ).bind(terminal).fetch_one(&pool).await.unwrap();
    assert_eq!(low_count, 2);
    let now = Utc::now();
    sqlx::query("UPDATE terminals SET last_seen_at=$2 WHERE id=$1")
        .bind(terminal)
        .bind(now - TimeDelta::seconds(90))
        .execute(&pool)
        .await
        .unwrap();
    expire_heartbeats(&pool, now, TimeDelta::seconds(90))
        .await
        .unwrap();
    expire_heartbeats(&pool, now, TimeDelta::seconds(90))
        .await
        .unwrap();
    assert_eq!(sqlx::query_scalar::<_,i64>(
        "SELECT count(*) FROM outbox_events WHERE aggregate_id=$1 AND event_type='terminal.offline.v1'",
    ).bind(terminal).fetch_one(&pool).await.unwrap(),1);
    let identity = store.identity(&second_bearer).await.unwrap();
    assert_eq!(identity.acceptance_status, "draining");
    assert!(matches!(
        store
            .delete(terminal, identity.row_version, correlation)
            .await,
        Err(Error::Conflict("terminal_manages_target_devices", _))
    ));
    let rotated = serde_json::to_value(
        store
            .rotate(terminal, &second_bearer, identity.row_version, correlation)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        store.identity(&second_bearer).await,
        Err(Error::Authentication(_, _))
    ));
    let new_bearer = format!("Bearer {}", rotated["credential"].as_str().unwrap());
    assert_eq!(
        store.identity(&new_bearer).await.unwrap().row_version,
        identity.row_version + 1
    );
}
