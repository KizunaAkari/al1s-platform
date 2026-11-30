use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use super::*;

#[test]
fn task_evidence_matches_the_python_allowlist_and_frozen_geometry() {
    let image = Uuid::from_u128(45);
    let legacy = Uuid::from_u128(46);
    let diagnostics = json!({"modules":[
      {"module_index":1,"definition_key":"frozen-a","result":{
        "success":false,"failed_step":{"number":1,"index":0},
        "failure_diagnosis":{"title":"找不到按钮","message":"未命中","private":"/private/device/history",
            "recognition":{"actual_score":0.7,"configured_threshold":0.8,
                "best_box":{"x":12,"y":24,"width":30,"height":41},"screen_size":{"width":320,"height":640}}},
        "failure_screenshot":{"artifact_id":image,"file_name":"结果.png","artifact_kind":"screenshot","path":"/private"},
        "recognition_failure":{"stage":"click_target","algorithm":"TemplateMatch","step_index":0,
             "rule_index":0,"best_score":0.7,"threshold":0.8,"consecutive_misses":4,"timeout_seconds":30},
        "execution_failure":{"step_index":0,"rule_index":0,"elapsed_seconds":31.24}}},
      {"module_index":2,"definition_key":"frozen-b","result":{"success":false,
          "failure_screenshot":{"artifact_id":legacy},"failure_screenshot_error":"lost"}}
    ]});
    let manifest = json!({
      "modules":[{"position":4,"definition_key":"frozen-b"},{"position":1,"definition_key":"frozen-a"}],
      "definitions":{
        "frozen-a":{"script_name":"规则","target":{"screen_size":{"width":320,"height":640}},
           "steps":[{"parameters":{}}],
           "independent_rules":[{"name":"通知","parameters":{"execution_mode":"image_center",
               "click_template_rect":{"x":10,"y":20,"width":30,"height":40},
               "click_search_region":{"x":1,"y":2,"width":30,"height":40}}}]},
        "frozen-b":{"steps":[{"parameters":{}}]}
      }
    });
    let evidence = frozen_evidence(&manifest, &diagnostics);
    let mut projected = details(&diagnostics);
    for entry in &mut projected {
        entry.recognition_geometry = entry
            .screenshot_id
            .and_then(|id| evidence.geometries.get(&id).cloned());
    }
    let actual = json!({"items":projected,"screenshots":captures(&diagnostics),
        "recognitions":evidence.recognition,"contexts":evidence.contexts});
    assert!(!actual.to_string().contains("/private"));
    assert_eq!(
        actual["items"][0]["recognition_geometry"]["match_passed"],
        false
    );
    assert_eq!(
        actual["items"][0]["recognition_geometry"]["search_region"],
        Value::Null
    );
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut child=Command::new(python).current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-c",r#"
from dataclasses import asdict, replace
from al1s.execution.failure_details import failure_details
from al1s.execution.task_captures import task_captures
from al1s.maa.task_failure_diagnostics import project_task_failure_contexts, project_task_recognition_failures
from al1s.maa.task_failure_geometry import project_task_failure_geometries
import json,sys
manifest,diagnostic=json.loads(sys.stdin.buffer.read())
geometry=project_task_failure_geometries(manifest,diagnostic)
print(json.dumps(dict(items=[asdict(replace(i,recognition_geometry=geometry.get(str(i.screenshot_id)))) for i in failure_details(diagnostic)],
   screenshots=[asdict(i) for i in task_captures(diagnostic)],
   recognitions=[i.model_dump() for i in project_task_recognition_failures(manifest,diagnostic)],
   contexts=[i.model_dump() for i in project_task_failure_contexts(manifest,diagnostic)]), default=str))
"#]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&(manifest, diagnostics)).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        actual,
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    );
}

#[test]
fn forged_module_keys_cannot_project_recognition_or_geometry() {
    let diagnostic = json!({"module_index":1,"definition_key":"different","recognition_failure":{
        "step_index":0,"stage":"recognition","algorithm":"OCR"}});
    let manifest = json!({"modules":[{"position":0,"definition_key":"actual"}],
        "definitions":{"actual":{"steps":[{}],"script_name":"fixture"}}});
    let projected = frozen_evidence(&manifest, &diagnostic);
    assert!(
        projected.recognition.is_empty()
            && projected.contexts.is_empty()
            && projected.geometries.is_empty()
    );
}
