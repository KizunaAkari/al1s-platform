use serde_json::{Map, json};

use super::{Candidate, CapabilityRequirements, Resource, select};
use uuid::Uuid;

#[test]
fn resource_selection_preserves_terminal_and_phone_scope() {
    let id = Uuid::from_u128;
    let mut item = Candidate {
        occurrence: id(10),
        task: id(11),
        source: "maa".to_owned(),
        content: "script:fixture".to_owned(),
        parameters: Map::new(),
        terminal: None,
        target: None,
        timeout: 20,
        retries: 0,
        video: false,
    };
    let need = CapabilityRequirements {
        min_protocol_version: 2,
        architectures: vec!["aarch64".to_owned()],
        min_memory_bytes: 2048,
        provider_keys: vec!["maa".to_owned(), "ocr".to_owned()],
        requires_target_device: true,
        ..CapabilityRequirements::default()
    };
    let resource = |terminal, protocol, memory, provider, devices| Resource {
        terminal: id(terminal),
        protocol,
        architecture: "aarch64".to_owned(),
        memory,
        storage: 4096,
        accelerator: None,
        providers: if provider {
            vec!["maa".to_owned(), "ocr".to_owned()]
        } else {
            vec!["maa".to_owned()]
        },
        devices,
    };
    let observed = [
        resource(1, 1, 4096, true, vec![id(101)]),
        resource(2, 2, 1024, true, vec![id(102)]),
        resource(3, 2, 4096, false, vec![id(103)]),
        resource(4, 2, 4096, true, vec![]),
        resource(5, 2, 4096, true, vec![id(105), id(106)]),
        resource(6, 3, 4096, true, vec![id(107)]),
    ];
    assert_eq!(
        select(&item, &need, &observed),
        Some((id(5), Some(id(105))))
    );
    item.target = Some(id(107));
    assert_eq!(
        select(&item, &need, &observed),
        Some((id(6), Some(id(107))))
    );
    item.terminal = Some(id(5));
    assert!(select(&item, &need, &observed).is_none());
    item.terminal = None;
    item.target = None;
    let wire_need = json!({"min_protocol_version":2,"provider_keys":["maa","ocr"]});
    let unbound = serde_json::from_value::<CapabilityRequirements>(wire_need).unwrap();
    assert_eq!(select(&item, &unbound, &observed), Some((id(2), None)));
}
