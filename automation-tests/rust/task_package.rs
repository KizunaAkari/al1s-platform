use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::package::{
    CapabilityRequirements, FrozenExecution, PackageAttempt, PackageResource, build,
};

#[test]
fn task_package_matches_existing_builder_bytes_and_sha256() {
    let id = Uuid::from_u128;
    let created = "2026-11-30T12:30:00.120000+08:00".parse().unwrap();
    let snapshot = FrozenExecution {
        execution_id: id(2),
        snapshot_id: id(3),
        terminal_id: id(4),
        target_device_id: Some(id(5)),
        schema_version: 1,
        source_module: "maa".into(),
        logical_content_id: "script:fixture".into(),
        revision_id: "fixture-r1".into(),
        manifest_hash: "a".repeat(64),
        manifest: json!({"steps":[{"action":"wait_text","text":"领取奖励","seconds":0.00001}]})
            .as_object()
            .unwrap()
            .clone(),
        parameters: json!({"speed":1.0,"value":-0.0})
            .as_object()
            .unwrap()
            .clone(),
        capability_requirements: CapabilityRequirements {
            schema_version: 1,
            min_protocol_version: 1,
            architectures: vec!["arm64".into()],
            min_memory_bytes: 0,
            min_storage_bytes: 0,
            accelerator_type: None,
            provider_keys: vec!["maa".into(), "ocr".into()],
            requires_target_device: true,
        },
        timeout_seconds: 90,
        max_retries: 2,
        record_video: true,
    };
    let attempt = PackageAttempt {
        attempt_id: id(6),
        attempt_no: 2,
        available_at: created,
        enqueued_at: "2026-11-30T12:00:00+08:00".parse().unwrap(),
    };
    let resources = [
        PackageResource {
            blob_id: id(7),
            resource_key: "maa/scene".into(),
            role: "template".into(),
            sha256: "b".repeat(64),
            size_bytes: 20,
            media_type: "image/png".into(),
        },
        PackageResource {
            blob_id: id(8),
            resource_key: "maa/icon".into(),
            role: "template".into(),
            sha256: "c".repeat(64),
            size_bytes: 21,
            media_type: "image/png".into(),
        },
    ];
    let package = build(id(1), &attempt, &snapshot, &resources, created);
    let interpreter = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut child = Command::new(interpreter).args([
        "-I","-B","-X","utf8","-c",
        "import sys,json; from datetime import datetime; from uuid import UUID; from types import SimpleNamespace as N; sys.path.insert(0,sys.argv[1]); \
         from al1s.execution.package_builder import build_task_package_manifest,canonical_package_text; \
         from al1s.execution.scheduling_types import CapabilityRequirements; \
         from al1s.execution.delivery_types import PackageResource; \
         d=json.load(sys.stdin); \
         source=d['source']; \
         snapshot=N(schema_version=d['snapshot_schema_version'],execution_id=UUID(d['execution_id']),snapshot_id=UUID(d['snapshot_id']),terminal_id=UUID(d['terminal_id']),target_device_id=UUID(d['target_device_id']),source_module=source['module'],logical_content_id=source['logical_content_id'],revision_id=source['revision_id'],manifest_hash=source['manifest_hash'],manifest=d['manifest'],parameters=d['parameters'],capability_requirements=CapabilityRequirements(**d['capability_requirements']),timeout_seconds=d['timeout_seconds'],max_retries=d['max_retries'],record_video=d['record_video']); \
         attempt=N(attempt_id=UUID(d['attempt_id']),attempt_no=d['attempt_no'],**{k:datetime.fromisoformat(v) for k,v in d['queue_order'].items()}); \
         resources=tuple(PackageResource(UUID(x['blob_id']),x['resource_key'],x['role'],x['sha256'],x['size'],x['media_type']) for x in d['resources']); \
         body,digest=build_task_package_manifest(package_id=UUID(d['package_id']),attempt=attempt,snapshot=snapshot,resources=resources,created_at=datetime.fromisoformat(d['created_at'])); \
         print(json.dumps({'body':canonical_package_text(body),'hash':digest},ensure_ascii=True))",
    ]).arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&package.body).unwrap())
        .unwrap();
    let legacy = child.wait_with_output().unwrap();
    assert!(
        legacy.status.success(),
        "{}",
        String::from_utf8_lossy(&legacy.stderr)
    );
    let expected: Value = serde_json::from_slice(&legacy.stdout).unwrap();
    assert_eq!(expected["body"], package.canonical_body);
    assert_eq!(expected["hash"], package.hash);
}
