use std::{
    path::Path,
    process::{Command, Stdio},
};

use super::*;

fn script(id: u128, kind: &str, name: &str, document: Value) -> Script {
    let mut document = document;
    document["script_type"] = json!(kind);
    Script {
        id: Uuid::from_u128(id),
        name: name.into(),
        package: "com.example.archive".into(),
        display_name: "示例分类".into(),
        document,
    }
}

#[test]
fn portable_and_strategy_archives_match_python_entries_and_digests() {
    let doc = json!({"version":2,"steps":[{"action":"wait","seconds":0.00001,"capture~/image":"data:image/jpeg;base64,YQ=="}],
        "target":{"application_package":"com.example.archive"},"cleanup_on_finish":false});
    let mut cases = Vec::new();
    for (scripts, strategy) in [
        (vec![script(1, "module_process", "收集", doc.clone())], None),
        (
            vec![
                script(2, "module_start", "开始", doc.clone()),
                script(1, "module_process", "收集", doc.clone()),
                script(
                    3,
                    "module_end",
                    "结束",
                    json!({"version":2,"steps":[{"action":"cleanup"}],"cleanup_on_finish":true,
                "target":{"application_package":"com.example.archive"}}),
                ),
            ],
            Some(
                json!({"name":"计划","default_parameters":{"limit":3.25},"modules":[
                {"source_script_id":Uuid::from_u128(2),"wait_after_ms":3},{"source_script_id":Uuid::from_u128(1),"wait_after_ms":500},
                {"source_script_id":Uuid::from_u128(1),"wait_after_ms":0},{"source_script_id":Uuid::from_u128(3),"wait_after_ms":0}]}),
            ),
        ),
    ] {
        let reference=scripts.iter().map(|entry|json!({"source_script_id":entry.id,"name":entry.name,
            "package_name":entry.package,"display_name":entry.display_name,"document":entry.document})).collect::<Vec<_>>();
        let bytes = encode(scripts, strategy.clone(), Utc::now()).unwrap();
        cases.push(json!({"zip":STANDARD.encode(bytes),"scripts":reference,"strategy":strategy}));
    }
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut process=Command::new(python).current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-c",r#"
import base64,io,json,sys,zipfile
from al1s.maa.archive import parse_script_archive
from al1s.maa.archive_writer import ExportScript,build_script_archive
for case in json.loads(sys.stdin.buffer.read()):
    rust=base64.b64decode(case['zip'])
    python=build_script_archive([ExportScript(**s) for s in case['scripts']],strategy=case['strategy'])
    old=parse_script_archive(python)
    new=parse_script_archive(rust)
    assert old.logical_sha256==new.logical_sha256, (old.logical_sha256,new.logical_sha256)
    assert len(new.resources)==1
    assert new.resource_reference_count==(2 if case['strategy'] else 1)
    with zipfile.ZipFile(io.BytesIO(rust)) as a,zipfile.ZipFile(io.BytesIO(python)) as b:
        assert a.namelist()==b.namelist(),(a.namelist(),b.namelist())
        for item in a.infolist():
            assert item.date_time==(1980,1,1,0,0,0),item.date_time
            assert item.create_system==0,item.create_system
            assert item.compress_type==zipfile.ZIP_DEFLATED
            if item.filename=='manifest.json':
                left=json.loads(a.read(item.filename)); right=json.loads(b.read(item.filename))
                left.pop('generated_at'); right.pop('generated_at')
                assert left==right,(left,right)
            else:
                assert a.read(item.filename)==b.read(item.filename),item.filename
"#]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    process
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&cases).unwrap())
        .unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn archive_rejects_unresolved_resources_invalid_mime_and_digest_conflicts() {
    for document in [
        json!({"x":{"$blob":"unresolved"}}),
        json!({"x":"data:image/png;base64,%%"}),
        json!({"x":"data:image/../../path;base64,YQ=="}),
        json!({"x":"data:image/png;base64,YQ==","y":"data:image/jpeg;base64,YQ=="}),
    ] {
        assert!(matches!(
            encode(
                vec![script(1, "module_process", "fixture", document)],
                None,
                Utc::now()
            ),
            Err(Error::Domain {
                code: "archive_export_invalid",
                ..
            })
        ));
    }
}
