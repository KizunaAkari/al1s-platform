use std::collections::BTreeMap;

use serde_json::json;
use uuid::Uuid;

use super::super::{lineup, options};
use super::{
    identity, manifest_hash, recovery_targets, reject_cycles, strategy_wire, verify_manifest,
};

#[test]
fn frozen_strategy_checks_saved_modules_but_points_at_current_scripts() {
    let id = Uuid::from_u128;
    let defaults = json!({"consume":"默认","limit":1});
    let modules = vec![
        (0, "start".to_owned(), 200, id(7), id(30)),
        (1, "process".to_owned(), 0, id(8), id(40)),
        (2, "process".to_owned(), 100, id(7), id(30)),
    ];
    let published = manifest_hash(&json!({
        "application_id":id(1),"schema_version":1,"default_parameters":defaults,
        "modules":[
            {"position":0,"role":"start","wait_after_ms":200,"script_version_id":id(7)},
            {"position":1,"role":"process","wait_after_ms":0,"script_version_id":id(8)},
            {"position":2,"role":"process","wait_after_ms":100,"script_version_id":id(7)},
        ]
    }));
    verify_manifest(id(1), &modules, &defaults, &published).unwrap();
    let mut invalid = modules.clone();
    invalid[1].2 = 1;
    assert!(verify_manifest(id(1), &invalid, &defaults, &published).is_err());
    let current = BTreeMap::from([(id(30), id(50)), (id(40), id(60))]);
    let (revision, body) = strategy_wire(
        id(2),
        id(3),
        &published,
        defaults.clone(),
        &modules,
        &current,
    )
    .unwrap();
    assert_eq!(
        revision,
        format!(
            "strategy-save:{}",
            manifest_hash(&json!({
                "strategy_version_id":id(3),"script_versions":[id(50),id(60),id(50)]
            }))
        )
    );
    assert_eq!(
        body["modules"],
        json!([
            {"position":0,"role":"start","wait_after_ms":200,"definition_key":format!("recovery:{}",id(50))},
            {"position":1,"role":"process","wait_after_ms":0,"definition_key":format!("recovery:{}",id(60))},
            {"position":2,"role":"process","wait_after_ms":100,"definition_key":format!("recovery:{}",id(50))},
        ])
    );
    assert_eq!(body["default_parameters"], defaults);
    assert_eq!(body["strategy_manifest_hash"], published);
}

#[test]
fn recovery_edges_require_enabled_uuid_targets_and_reject_cycles() {
    let id = Uuid::from_u128;
    let manifest = json!({"steps":[
      {"failure_retry":{"enabled":true,"process_script_id":id(2)}},
      {"failure_retry":{"enabled":false,"process_script_id":id(3)}},
      {"failure_retry":{"enabled":true,"process_script_id":"invalid"}}
    ]});
    assert_eq!(recovery_targets(&manifest), vec![id(2)]);
    let mut graph = BTreeMap::from([(id(1), vec![id(2)]), (id(2), vec![id(3)]), (id(3), vec![])]);
    reject_cycles(&graph).unwrap();
    graph.insert(id(3), vec![id(1)]);
    assert!(reject_cycles(&graph).is_err());
    assert_eq!(identity(&format!("script:{}", id(1))).unwrap().1, id(1));
    assert!(identity("candidate:00000000-0000-0000-0000-000000000001").is_err());
}

#[test]
fn lineup_dispatch_keeps_image_resource_and_persisted_batch_model() {
    let id = Uuid::from_u128(10);
    let raw = json!({"recognition_mode":"portrait"});
    let opt = options(raw.as_object().unwrap()).unwrap();
    let definition = lineup(id, "catalog-fixture", "saved-model", opt.clone()).unwrap();
    assert_eq!(definition.revision, "saved-model:catalog-fixture");
    assert_eq!(definition.manifest["layout_hint"], "auto");
    assert_eq!(definition.manifest["recognition_mode"], "portrait");
    assert_eq!(definition.hash, manifest_hash(&json!(definition.manifest)));
    assert_eq!(definition.blobs[0].blob_id, id);
    assert_eq!(definition.blobs[0].key, "input.png");
    assert_eq!(
        definition.capability.provider_keys,
        ["lineup-recognition-v1"]
    );
    assert!(!definition.capability.requires_target_device);
    assert!(options(json!({"layout_hint":"unrecognized"}).as_object().unwrap()).is_err());
}
