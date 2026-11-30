use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    BlobReference, CompileError, ScriptVersion, canonical_json, compile, manifest_hash,
    validate_script_document,
};

const SCRIPT: &str = "00000000-0000-4000-8000-000000000001";
const VERSION: &str = "00000000-0000-4000-8000-000000000002";
const RECOVERY: &str = "00000000-0000-4000-8000-000000000003";
const BLOB: &str = "00000000-0000-4000-8000-000000000004";

#[test]
fn validator_matches_python_issue_order_and_messages() {
    let samples: Value = serde_json::from_str(include_str!(
        "../../backend/al1s-backend/contracts/maa-dsl-v2.examples.json"
    ))
    .unwrap();
    let mut cases: Vec<_> = [
        "valid",
        "valid_complex",
        "invalid",
        "invalid_typed",
        "invalid_complex",
        "invalid_branch",
    ]
    .into_iter()
    .map(|key| samples[key].clone())
    .collect();
    cases.push(json!({
        "version": 2, "script_type": "module_start", "Shell": "fixture",
        "target": {"application_package": "com.test.app", "screen_size":{"width":10,"height":10}},
        "steps": [
            {"action":"start","skip_condition":{"enabled":true,"skip_to_step_index":1,"operator":"bad","value":true},
             "failure_retry":{"enabled":true,"process_script_id":"bad","max_retries":21}},
            {"action":"tap","x":200,"y":4,"post_assertion":{"enabled":true,"recognition_mode":"text","text":"","timeout_seconds":0}},
            {"action":"wait_click","click_mode":"image","template_base64":{"$blob":"bad","sha256":"bad","media_type":"","size_bytes":-1},
             "image_branches":[{"click_mode":"image","threshold":-1}]}
        ],
        "global_popups":[{"enabled":null,"click_mode":"color_marker","recognition_mode":"text","text":"","from_step_index":0,"step_indexes":[4]}]
    }));
    cases.push(json!({
        "version":2,"script_type":"module_end","target":{"application_package":"com.test.app"},
        "steps": samples["core_actions"].as_array().unwrap().iter().map(|a| json!({"action":a})).collect::<Vec<_>>()
    }));
    let input: Vec<_> = cases
        .into_iter()
        .flat_map(|value| [json!([value, false]), json!([value, true])])
        .collect();
    let interpreter = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut process = Command::new(interpreter)
        .args([
            "-I","-B","-X","utf8","-c",
            "import sys,json; from dataclasses import asdict; sys.path.insert(0,sys.argv[1]); \
             from al1s.maa.validation import validate_script_document; \
             print(json.dumps([asdict(validate_script_document(doc,allow_inline_resources=allow)) for doc,allow in json.load(sys.stdin)]))",
        ])
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    process
        .stdin
        .take()
        .unwrap()
        .write_all(serde_json::to_string(&input).unwrap().as_bytes())
        .unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(input.len(), expected.len());
    for (index, (case, prior)) in input.iter().zip(expected.iter()).enumerate() {
        let ours = validate_script_document(&case[0], case[1].as_bool().unwrap());
        assert_eq!(
            serde_json::to_value(ours).unwrap(),
            *prior,
            "validation case {index}"
        );
    }
}

fn reference(manifest: &Value, references: &[BlobReference]) -> Value {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut process = Command::new(python)
        .args([
            "-I", "-B", "-X", "utf8", "-c",
            "import json,sys; from datetime import datetime,UTC; from uuid import UUID; \
             sys.path.insert(0,sys.argv[1]); \
             from al1s.maa.compiler import MaaRegisteredActionCompiler; \
             from al1s.maa.types import ScriptVersionRecord,ScriptBlobReference; \
             from al1s.execution.definitions import canonical_manifest_hash; \
             data=json.load(sys.stdin); manifest=data['manifest']; digest=canonical_manifest_hash(manifest); \
             v=UUID(sys.argv[3]); \
             frozen=ScriptVersionRecord(v,UUID(sys.argv[2]),1,2,digest,manifest,datetime(2026,11,30,tzinfo=UTC)); \
             refs=[ScriptBlobReference(v,UUID(r[1]),r[0],r[2],i) for i,r in enumerate(data['refs'])]; \
             out=MaaRegisteredActionCompiler().compile(frozen,refs,script_name='  Fixture  ',recovery_keys={UUID(sys.argv[4]):'recovery/test'}); \
             canonical=lambda obj: json.dumps(obj,sort_keys=True,ensure_ascii=False,separators=(',',':')); \
             print(json.dumps({'digest':digest,'canonical_manifest':canonical(manifest),'canonical_definition':canonical(out.definition),'providers':out.provider_keys},ensure_ascii=True))",
        ])
        .arg(backend)
        .args([SCRIPT, VERSION, RECOVERY])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start existing Python compiler");
    let refs: Vec<_> = references
        .iter()
        .map(|r| json!([r.json_pointer, r.blob_id.to_string(), r.resource_role]))
        .collect();
    process
        .stdin
        .take()
        .unwrap()
        .write_all(canonical_json(&json!({"manifest":manifest,"refs":refs})).as_bytes())
        .unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn version<'a>(manifest: &'a Value, hash: &'a str) -> ScriptVersion<'a> {
    ScriptVersion {
        script_id: SCRIPT.parse().unwrap(),
        version_id: VERSION.parse().unwrap(),
        manifest,
        manifest_hash: hash,
    }
}

fn parity(manifest: &Value, references: &[BlobReference]) {
    let prior = reference(manifest, references);
    let hash = manifest_hash(manifest);
    assert_eq!(hash, prior["digest"]);
    assert_eq!(canonical_json(manifest), prior["canonical_manifest"]);
    let recovery = HashMap::from([(RECOVERY.parse::<Uuid>().unwrap(), "recovery/test".into())]);
    let result = compile(
        version(manifest, &hash),
        references,
        Some("  Fixture  "),
        &recovery,
    )
    .unwrap();
    assert_eq!(
        canonical_json(&result.definition),
        prior["canonical_definition"]
    );
    assert_eq!(json!(result.provider_keys), prior["providers"]);
}

#[test]
fn known_maa_documents_match_the_python_compiler_byte_for_byte() {
    let fixtures: Value = serde_json::from_str(include_str!(
        "../../backend/al1s-backend/contracts/maa-dsl-v2.examples.json"
    ))
    .unwrap();
    parity(&fixtures["valid"], &[]);
    parity(&fixtures["valid_complex"], &[]);
    let actions = fixtures["core_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| json!({"action":action}))
        .collect::<Vec<_>>();
    parity(&json!({"version":2,"steps":actions}), &[]);
}

#[test]
fn wrapper_order_resource_pointer_encoding_and_float_bytes_match_python() {
    let manifest = json!({
        "version":2,
        "target":{"application_package":"com.example.game","z":1e-4,"é":1e-5,"大":1e16,"n":-0.0},
        "steps":[
            {"action":"recognize_execute","recognition_mode":"text","execution_mode":"match_center",
             "wait_after_execution_seconds":1.5,"skip_condition":{"enabled":true,"mode":"execution_failure"},
             "post_assertion":{"enabled":true,"recognition_mode":"text"},
             "failure_retry":{"enabled":true,"process_script_id":RECOVERY,"max_retries":2},
             "tilde~/key":{"$blob":BLOB,"media_type":"image/png","sha256":"fixture","size_bytes":8}},
            {"action":"home","wait_before_execution_seconds":2.0,"wait_after_execution_seconds":0},
            {"action":"wait_image","consecutive_match_count":3,"region_previews":[]}
        ],
        "global_popups":[{"recognition_mode":"text","enabled":false}],
        "cleanup_on_finish":true
    });
    let reference = BlobReference {
        json_pointer: "/steps/0/tilde~0~1key".into(),
        blob_id: BLOB.parse().unwrap(),
        resource_role: "recognition".into(),
    };
    parity(&manifest, &[reference]);
    let result = compile(
        version(&manifest, "invalid-hash"),
        &[],
        None,
        &HashMap::new(),
    );
    assert_eq!(result, Err(CompileError::ManifestHashMismatch));
    let manifest = json!({"steps":[{"action":"wait_click","template":{"$blob":BLOB,"media_type":"image/png","sha256":"fixture","size_bytes":8}}]});
    assert_eq!(
        compile(
            version(&manifest, &manifest_hash(&manifest)),
            &[],
            None,
            &HashMap::new()
        ),
        Err(CompileError::MissingResource)
    );
}
