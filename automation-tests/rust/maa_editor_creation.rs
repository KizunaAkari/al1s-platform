use std::{path::Path, process::Command};

use super::*;
use crate::quick_tests::validate_manifest;

#[test]
fn generated_end_document_matches_python_and_passes_static_validation() {
    let package = "com.example.editor";
    let rust = default_end_manifest(package);
    assert!(validate_manifest(&rust, "module_end", package).is_empty());
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let output=Command::new(python).current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args(["-c","import json,sys; from al1s.maa.default_documents import default_end_manifest; print(json.dumps(default_end_manifest(sys.argv[1])))",package])
        .output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reference = serde_json::from_slice::<Value>(&output.stdout).unwrap();
    assert_eq!(rust, reference);
    assert_eq!(
        al1s_maa::manifest_hash(&rust),
        al1s_maa::manifest_hash(&reference)
    );
}
