use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use super::*;

#[path = "lineup_result_fixture.rs"]
mod fixture;

#[test]
fn matches_python_result_validation_attention_and_annotation_precedence() {
    let catalog = Catalog::load(&crate::lineup::asset_directory()).unwrap();
    let modern = fixture::result(&catalog.version);
    let mut conflicted = modern.clone();
    conflicted["slots"][0]["image_id"] = json!(10002);
    let mut unresolved = modern.clone();
    unresolved["slots"][0]["image_id"] = json!(10098);
    unresolved["slots"][0]["ocr_id"] = Value::Null;
    unresolved["slots"][0]["ocr_text"] = json!("星野（临战）");
    unresolved["slots"][0]["score"] = json!(0.89);
    unresolved["slots"][0]["margin"] = json!(0.31);
    let mut resolved = unresolved.clone();
    resolved["slots"][0]["score"] = json!(0.90);
    let mut wrong_bounds = modern.clone();
    wrong_bounds["slots"][0]["box"] = json!([9, 9, 2, 2]);
    let mut false_size = modern.clone();
    false_size["team_sizes"]["attack"] = json!(2);
    let mut v3 = modern.clone();
    v3["model_version"] = json!(MODEL_V3);
    for index in 1..6 {
        v3["slots"][index]["present"] = json!(true);
        v3["slots"][index]["box"] = json!([0, 0, 1, 1]);
    }
    v3.as_object_mut().unwrap().remove("team_sizes");
    let mut v2 = modern.clone();
    v2["model_version"] = json!(MODEL_V2);
    v2["attack_side"] = json!("right");
    v2["slots"][0]["image_id"] = json!(10000);
    v2["slots"][0]["score"] = json!(0.72);
    v2["slots"][0]["margin"] = json!(0.08);
    let mut v1 = v2.clone();
    v1["model_version"] = json!(MODEL_V1);
    v1.as_object_mut().unwrap().remove("attack_side");
    let records = json!([
        modern,
        conflicted,
        unresolved,
        resolved,
        wrong_bounds,
        false_size,
        v3,
        v2,
        v1
    ]);
    let confirmed = json!({"state":"confirmed","teams":{"attack":1},"slots":[{"side":"attack","index":0,
        "student_id":10002,"regions":[{"kind":"portrait","box":[0,0,2,2]}]}]});
    let details = json!([
        {"state":"uploaded","result":null,"review":null,"annotation":null},
        {"state":"failure","result":null,"review":null,"annotation":confirmed},
        {"state":"success","result":records[0],"review":[null],"annotation":null},
        {"state":"success","result":records[1],"review":null,"annotation":null},
        {"state":"success","result":records[0],"review":null,"annotation":{"state":"draft"}},
    ]);
    let workload = json!({"records":records,"details":details,"catalog_version":catalog.version});
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut command = Command::new(python)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-c", concat!("import json,sys; from al1s.lineup.results import validated_result; ",
            "from al1s.lineup.attention import attention_reason,effective_lineup; ",
            "data=json.loads(sys.stdin.buffer.read()); rule=dict(width=10,height=10,catalog_version=data['catalog_version']); ",
            "json.dump(dict(results=[validated_result(r,rule) for r in data['records']], ",
            "details=[[attention_reason(d),effective_lineup(d)] for d in data['details']]),sys.stdout)")])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    command
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&workload).unwrap())
        .unwrap();
    let output = command.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reference: Value = serde_json::from_slice(&output.stdout).unwrap();
    for (index, raw) in records.as_array().unwrap().iter().enumerate() {
        let actual = validated(&catalog, raw, &catalog.version, 10, 10);
        assert_eq!(
            json!(actual),
            reference["results"][index],
            "result fixture {index}"
        );
    }
    for (index, detail) in details.as_array().unwrap().iter().enumerate() {
        assert_eq!(
            json!([attention(detail), usable(detail)]),
            reference["details"][index],
            "projection fixture {index}"
        );
    }
}
