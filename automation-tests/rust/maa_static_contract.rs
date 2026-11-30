use super::*;

#[test]
fn static_gate_applies_candidate_kind_application_and_escaped_resource_paths() {
    let manifest = json!({"version":2,"script_type":"module_process",
        "target":{"application_package":"com.example.game"},"cleanup_on_finish":false,
        "steps":[{"action":"wait","seconds":1}]});
    assert!(validate_manifest(&manifest, "module_process", "com.example.game").is_empty());
    let conflicts = validate_manifest(&manifest, "module_start", "com.example.other");
    assert_eq!(
        conflicts.iter().map(|issue| issue.code).collect::<Vec<_>>(),
        ["script_type_mismatch", "script_application_mismatch"]
    );
    let id = Uuid::new_v4();
    let doc = json!({"slot/~ctrl_base64":{"$blob":id,"sha256":"a".repeat(64),
        "media_type":"image/png","size_bytes":123}});
    let mut resources = Vec::new();
    declared(&doc, String::new(), &mut resources).unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0].id, id);
    assert_eq!(resources[0].role, "slot/~ctrl");
    assert_eq!(resources[0].pointer, "/slot~1~0ctrl_base64");
}
