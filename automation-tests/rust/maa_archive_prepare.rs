use std::{io::Cursor, path::Path, process::Command};

use base64::{Engine, engine::general_purpose::STANDARD};

use super::*;

#[test]
fn import_preparation_matches_python_target_rebinding_recovery_and_selection_hash() {
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let output=Command::new(python).current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-c",r#"
import base64, json
from unittest.mock import Mock
from uuid import UUID
from al1s.api.maa_import_selection import selection_header
from al1s.maa.archive_writer import ExportScript, build_script_archive
from al1s.maa.import_service import MaaArchiveImportService
from al1s.maa.errors import MaaDomainError

package='com.example.game'
root='00000000-0000-0000-0000-000000000001'
dependency='00000000-0000-0000-0000-0000000000ab'
data=dict(version=2,script_type='module_process',cleanup_on_finish=False)
recovery=ExportScript(dependency,'修复',package,'分类',dict(data,steps=[dict(action='wait',seconds=1)],target=dict(application_package=package)))
def bundle(target):
    step=dict(action='tap',x=4,y=7,failure_retry=dict(enabled=False,process_script_id=target,max_retries=1))
    first=ExportScript(root,'入口',package,'分类',dict(data,steps=[step],target=dict(application_package='com.obsolete',
        screen_size=dict(width=64,height=96),agent_id='old')))
    return build_script_archive([first,recovery])

options=json.dumps(dict(target_applications={'测试😀':root,package:dependency},confirmed_overwrites={root:3}))
selection=selection_header(options)
service=MaaArchiveImportService(Mock(),Mock())
service._start_batch=lambda parsed:(None,False)
valid=bundle(dependency.upper())
invalid=bundle('00000000-0000-0000-0000-000000000099')
parsed,_,_=service.prepare_archive(valid,**selection)
prepared=service._prepare_scripts(parsed)
try:
    service.prepare_archive(invalid,**selection)
except MaaDomainError as error:
    reason=error.code
else:
    raise RuntimeError('fixture must fail validation')
print(json.dumps(dict(options=options, good=base64.b64encode(valid).decode(), bad=base64.b64encode(invalid).decode(),
    confirmation=parsed.logical_sha256, rejected=reason, rows=[dict(document=p.document,rebound='legacy_target_rebound' in p.migration_codes) for p in prepared])))
"#]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fixture: Value = serde_json::from_slice(&output.stdout).unwrap();
    let header = fixture["options"].as_str().unwrap();
    let options = Selection::from_header(Some(header)).unwrap();
    let bytes = STANDARD.decode(fixture["good"].as_str().unwrap()).unwrap();
    let mut prepared = PreparedArchive::open(Cursor::new(bytes), Intake::Upload, options).unwrap();
    assert_eq!(
        prepared.logical_sha256,
        fixture["confirmation"].as_str().unwrap()
    );
    assert_eq!(prepared.selection.target_applications.len(), 2);
    assert_eq!(prepared.selection.confirmed_overwrites.len(), 1);
    for (index, expected) in fixture["rows"].as_array().unwrap().iter().enumerate() {
        let script = prepared.script(index).unwrap();
        assert_eq!(
            json!({"document":script.document,"rebound":script.target_rebound}),
            *expected
        );
    }
    let bad = STANDARD.decode(fixture["bad"].as_str().unwrap()).unwrap();
    let result = PreparedArchive::open(
        Cursor::new(bad),
        Intake::Stored,
        Selection::from_header(Some(header)).unwrap(),
    );
    assert!(
        matches!(result,Err(Error::Domain{code,..}) if Some(code)==fixture["rejected"].as_str())
    );
}

#[test]
fn import_selection_rejects_unknown_keys_and_nonpositive_or_coerced_versions() {
    let id = "00000000-0000-0000-0000-000000000001";
    for value in [
        json!({"confirmed_overwrites":{(id):0}}),
        json!({"confirmed_overwrites":{(id):true}}),
        json!({"confirmed_overwrites":{(id):"2"}}),
        json!({"target_applications":{},"other":1}),
    ] {
        assert!(matches!(
            Selection::from_header(Some(&value.to_string())),
            Err(Error::Domain {
                code: "archive_selection_invalid",
                ..
            })
        ));
    }
    assert!(matches!(
        Selection::from_header(Some(&" ".repeat(65_537))),
        Err(Error::Domain {
            code: "archive_selection_invalid",
            ..
        })
    ));
    assert!(
        Selection::from_header(None)
            .unwrap()
            .target_applications
            .is_empty()
    );
}
