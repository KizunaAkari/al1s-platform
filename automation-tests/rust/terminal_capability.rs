use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use super::*;

#[test]
fn terminal_capability_hash_matches_python_for_nested_facts_and_unsorted_providers() {
    let fixture = json!({
        "revision": 1, "schema_version": 1, "protocol_version": 2,
        "agent_version": "fixture", "os_name": "Linux", "os_version": "测试",
        "architecture": "aarch64", "cpu_cores": 4, "memory_bytes": 2147483648i64,
        "storage_available_bytes": 0,
        "accelerator_type": null, "low_resource": true,
        "provider_keys": ["scrcpy", "maa", "editor-session-v1"],
        "details": {"examples": [0.0000005, -0.0, {"二": [1,1.0], "a": 3}], "adb":{"online_devices":2}}
    });
    let input: PublishCapability = serde_json::from_value(fixture.clone()).unwrap();
    assert!(input.manifest.valid());
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut child = Command::new(python)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args([
            "-c",
            r#"
import json, sys
from al1s.execution.resource_base import ResourceServiceBase
from al1s.execution.types import CapabilityManifest
data = json.loads(sys.stdin.buffer.read())
data.pop('revision')
print(ResourceServiceBase._manifest_hash(CapabilityManifest(**data)))
"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&fixture).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        input.manifest.hash(),
        String::from_utf8(output.stdout).unwrap().trim()
    );
    assert_eq!(input.manifest.provider_keys[0], "scrcpy");
}
