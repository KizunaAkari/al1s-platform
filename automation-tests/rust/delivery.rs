use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use uuid::Uuid;

use super::permit::Permit;
use super::{CancelOutcome, PermitSigner, acknowledgement_hash, report_hash};
use crate::http::{RequestId, delivery_routes};

const KEY: &str = "isolated-terminal-signing-key-for-tests";

#[test]
fn terminal_result_diagnostics_match_python_size_and_event_projection() {
    use super::result::{conditional_skips, diagnostic_size};

    let diagnostic = json!({"modules":[
        {"result":{"conditional_skips":[
            {"target_step_number":7,"mode":"image","operator":"unknown","threshold":0.75,
             "trigger_step_number":3,"capture":{"artifact_id":Uuid::from_u128(20),"path":"private/path"}},
            {"value":1e99,"scope":"until_step","mode":"numeric","operator":"gt","target_step_number":true,
             "threshold":1e110,"module_step_number":4,"node_log":"opaque details"},
        ]}},
        {"result":null},
    ],"message":"字符 🧪 : , \"","bool":true});
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let snippet = concat!(
        "import json,sys\n",
        "sys.path.insert(0,sys.argv[1])\n",
        "from al1s.execution.diagnostic_events import conditional_skip_metadata\n",
        "d=json.load(sys.stdin)\n",
        "print(json.dumps([len(json.dumps(d,ensure_ascii=False,allow_nan=False).encode()),conditional_skip_metadata(d)]))",
    );
    let mut process = Command::new(python)
        .args(["-I", "-B", "-X", "utf8", "-c", snippet])
        .arg(backend)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    process
        .stdin
        .take()
        .unwrap()
        .write_all(diagnostic.to_string().as_bytes())
        .unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
    let events = json!(conditional_skips(diagnostic.as_object()));
    assert_eq!(json!(diagnostic_size(&diagnostic)), expected[0]);
    assert_eq!(events, expected[1]);
    assert!(!events.to_string().contains("private/path"));
    assert!(!events.to_string().contains("opaque details"));
}

#[test]
fn offline_permit_and_report_hash_match_the_python_terminal_protocol() {
    let mut permit = Permit {
        id: Uuid::from_u128(10),
        attempt: Uuid::from_u128(11),
        package: Uuid::from_u128(12),
        execution: Uuid::from_u128(13),
        terminal: Uuid::from_u128(14),
        target: Some(Uuid::from_u128(15)),
        hash: "a".repeat(64),
        version: 1,
        digest: String::new(),
        status: "issued".to_owned(),
        issued_at: "2026-11-30T01:02:03.123456Z".parse().unwrap(),
        expires_at: "2026-12-01T01:02:03.123456Z".parse().unwrap(),
        row_version: 1,
    };
    let payload = json!({"warning": "任务日誌 🧪 \u{7f}", "number": 0.000_01, "a": null});
    let acknowledgement =
        json!({"command_id": Uuid::from_u128(10), "outcome": "already_completed"});
    let input = json!({
        "key": KEY, "permit_id":permit.id, "attempt_id":permit.attempt, "package_id":permit.package,
        "execution_id":permit.execution, "terminal_id":permit.terminal, "target_device_id":permit.target,
        "package_hash":permit.hash, "issued_at":permit.issued_at, "expires_at":permit.expires_at,
        "payload":payload, "ack":acknowledgement,
    });
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let snippet = concat!(
        "import json,sys\n",
        "from datetime import datetime\n",
        "from uuid import UUID\n",
        "sys.path.insert(0,sys.argv[1])\n",
        "from al1s.execution.delivery_support import payload_hash\n",
        "from al1s.execution.offline_permits import OfflinePermitSigner,OfflinePermitStatus,OfflineStartPermitRecord\n",
        "d=json.load(sys.stdin)\n",
        "p=OfflineStartPermitRecord(*(UUID(d[k]) for k in ('permit_id','attempt_id','package_id','execution_id','terminal_id','target_device_id')),",
        "d['package_hash'],1,'',OfflinePermitStatus.ISSUED,datetime.fromisoformat(d['issued_at']),",
        "datetime.fromisoformat(d['expires_at']),None,None,None,1)\n",
        "s=OfflinePermitSigner(d['key'])\n",
        "print(json.dumps([s.grant(p).token,s.token_digest_for(p),payload_hash(d['payload']),payload_hash(d['ack'])]))",
    );
    let mut process = Command::new(python)
        .args(["-I", "-B", "-X", "utf8", "-c", snippet])
        .arg(backend)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    process
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<String> = serde_json::from_slice(&output.stdout).unwrap();
    let signer = PermitSigner::new(KEY.to_owned(), 86400).unwrap();
    let wire = serde_json::to_value(signer.grant(&permit)).unwrap();
    assert_eq!(wire["token"], expected[0]);
    permit.digest = format!("{:x}", Sha256::digest(expected[0].as_bytes()));
    assert_eq!(permit.digest, expected[1]);
    assert!(signer.verify(&permit, &expected[0]));
    assert!(!signer.verify(&permit, "mutated-token"));
    permit.digest = "0".repeat(64);
    assert!(!signer.verify(&permit, &expected[0]));
    assert_eq!(report_hash(&payload), expected[2]);
    assert_eq!(
        acknowledgement_hash(Uuid::from_u128(10), CancelOutcome::AlreadyCompleted),
        expected[3]
    );
}

#[tokio::test]
async fn terminal_delivery_routes_validate_and_require_terminal_credentials() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:9/component_test")
        .unwrap();
    let signer = PermitSigner::new(KEY.to_owned(), 86400).unwrap();
    let catalog = crate::lineup::Catalog::load(&crate::lineup::asset_directory()).unwrap();
    let app = delivery_routes(pool, signer, std::sync::Arc::new(catalog))
        .layer(Extension(RequestId("fixture".parse().unwrap())));
    let id = Uuid::from_u128(20);
    let when = "2026-11-30T05:56:00+08:00";
    let empty = Body::empty();
    let ack = Request::post(format!("/api/v1/terminal/commands/{id}/acknowledgement"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"report_id":id,"outcome":"running_cancel_accepted","occurred_at":when})
                .to_string(),
        ))
        .unwrap();
    let receipt = Request::post(format!("/api/v1/terminal/task-packages/{id}/receipt"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"report_id":id,"attempt_id":id,"disposition":"accepted","occurred_at":when})
                .to_string(),
        ))
        .unwrap();
    let start = Request::post(format!("/api/v1/terminal/attempts/{id}/start"))
        .header(header::CONTENT_TYPE,"application/json")
        .body(Body::from(json!({"report_id":id,"package_id":id,"offline_permit_id":id,"offline_permit_token":"fixture","occurred_at":when}).to_string())).unwrap();
    let commands = Request::get("/api/v1/terminal/commands?limit=50")
        .body(Body::empty())
        .unwrap();
    let package = Request::get(format!("/api/v1/terminal/task-packages/{id}"))
        .body(empty)
        .unwrap();
    let prestart = Request::post(format!("/api/v1/terminal/attempts/{id}/prestart-failure"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"report_id":id,"package_id":id,"offline_permit_id":id,"occurred_at":when})
                .to_string(),
        ))
        .unwrap();
    let result = Request::post(format!("/api/v1/terminal/attempts/{id}/result"))
        .header(header::CONTENT_TYPE,"application/json")
        .body(Body::from(json!({"report_id":id,"package_id":id,"lease_id":id,"lease_version":1,"result":"success","occurred_at":when}).to_string()))
        .unwrap();
    for request in [commands, package, ack, receipt, start, prestart, result] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(
            body,
            json!({"code":"invalid_terminal_credential","message":"Terminal credential is invalid","request_id":"fixture"})
        );
    }
    let invalid = Request::get("/api/v1/terminal/commands?limit=51")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(invalid).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["detail"][0]["ctx"]["le"], 50);
}
