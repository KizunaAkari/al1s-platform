use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use super::*;

#[test]
fn pins_ordered_modules_and_matches_python_manifest_hash() {
    let [
        app,
        start,
        process,
        end,
        start_version,
        process_version,
        end_version,
    ] = std::array::from_fn(|index| Uuid::from_u128(index as u128 + 1));
    let definition: Definition =
        serde_json::from_value(json!({"start_script_id":start,"start_wait_after_ms":250,
      "process_modules":[{"script_id":process},{"script_id":process,"wait_after_ms":14400000}],
      "end_script_id":end,"default_parameters":{"threshold":1.25,"name":"测试"}}))
        .unwrap();
    definition.validate().unwrap();
    let scripts = [
        (start, "module_start", start_version),
        (process, "module_process", process_version),
        (end, "module_end", end_version),
    ]
    .into_iter()
    .map(|(id, kind, version)| {
        (
            id,
            ScriptPin {
                application: app,
                kind: kind.into(),
                status: "active".into(),
                current: Some(version),
            },
        )
    })
    .collect();
    let modules = pin_modules(app, &definition.requested(), &scripts).unwrap();
    assert_eq!(
        (
            modules[0].wait,
            modules[1].wait,
            modules[2].wait,
            modules[3].wait
        ),
        (250, 0, 14400000, 0)
    );
    assert_eq!(modules[1].version, modules[2].version);
    assert_eq!(modules[3].version, end_version);
    let rust = strategy_manifest(app, &modules, &definition.default_parameters);
    let input = json!({"application_id":app,"modules":modules.iter().map(Module::view).collect::<Vec<_>>(),
        "default_parameters":definition.default_parameters,"request":definition});
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut child=Command::new(python).current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-c",r#"
import json,sys
from uuid import UUID
from al1s.execution.definitions import canonical_manifest_hash
from al1s.maa.strategy_command_service import MaaStrategyCommandService
from al1s.maa.strategy_manifest import build_strategy_manifest
from al1s.maa.types import ProcessModuleInput, StrategyModuleRecord, StrategyModuleRole
raw=json.loads(sys.stdin.buffer.read())
app=UUID(raw['application_id'])
modules=[StrategyModuleRecord(app, m['position'], StrategyModuleRole(m['module_role']), UUID(m['script_version_id']), m['wait_after_ms']) for m in raw['modules']]
manifest=build_strategy_manifest(app, modules, default_parameters=raw['default_parameters'])
req=raw['request']
payload=MaaStrategyCommandService._request_payload(application_id=None,name=None,start_script_id=UUID(req['start_script_id']),
    process_modules=[ProcessModuleInput(UUID(s['script_id']),s['wait_after_ms']) for s in req['process_modules']],
    end_script_id=UUID(req['end_script_id']),start_wait_after_ms=req['start_wait_after_ms'],default_parameters=req['default_parameters'])
print(json.dumps([manifest,canonical_manifest_hash(manifest),canonical_manifest_hash(payload)]))
"#]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&input).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reference: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        reference,
        json!([
            rust,
            al1s_maa::manifest_hash(&rust),
            al1s_maa::manifest_hash(&input["request"])
        ])
    );
}

#[test]
fn rejects_missing_foreign_unsaved_and_wrong_role_modules_in_contract_order() {
    let [app, start, end, foreign] = std::array::from_fn(|_| Uuid::new_v4());
    let requested = [(start, "start", 0), (end, "end", 0)];
    let pin = |application, kind: &str, status: &str, current| ScriptPin {
        application,
        kind: kind.into(),
        status: status.into(),
        current,
    };
    let code = |result| match result {
        Err(Error::Domain { code, .. }) => code,
        _ => panic!("expected a strategy validation error"),
    };
    let mut scripts = HashMap::new();
    scripts.insert(start, pin(foreign, "module_start", "active", Some(start)));
    assert_eq!(
        code(pin_modules(app, &requested, &scripts)),
        "strategy_script_missing"
    );
    scripts.insert(end, pin(app, "module_process", "validation_pending", None));
    assert_eq!(
        code(pin_modules(app, &requested, &scripts)),
        "strategy_application_mismatch"
    );
    scripts.insert(start, pin(app, "module_start", "active", Some(start)));
    assert_eq!(
        code(pin_modules(app, &requested, &scripts)),
        "strategy_script_unsaved"
    );
    scripts.insert(end, pin(app, "module_process", "active", Some(end)));
    assert_eq!(
        code(pin_modules(app, &requested, &scripts)),
        "strategy_module_type_mismatch"
    );
    assert_eq!(normalize_strategy_name("  ＰLAN　").unwrap(), "plan");
    assert!(matches!(
        normalize_strategy_name("　"),
        Err(Error::Domain {
            code: "invalid_strategy_name",
            ..
        })
    ));
}
