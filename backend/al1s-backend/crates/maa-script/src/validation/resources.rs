use serde_json::Value;
use uuid::Uuid;

use super::{Issues, child, issue, nonempty};

const FORBIDDEN: &[&str] = &[
    "code",
    "command_line",
    "executable",
    "javascript",
    "powershell",
    "python",
    "shell",
];

pub(super) fn forbidden(value: &Value, pointer: &str, issues: &mut Issues) {
    match value {
        Value::Object(values) => {
            for (key, child_value) in values {
                let p = child(pointer, key);
                if FORBIDDEN.contains(&key.to_ascii_lowercase().as_str()) {
                    issue(
                        issues,
                        "arbitrary_code_not_allowed",
                        "Script data cannot contain executable code",
                        &p,
                    );
                }
                forbidden(child_value, &p, issues);
            }
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                forbidden(value, &format!("{pointer}/{index}"), issues);
            }
        }
        _ => {}
    }
}

pub(super) fn validate(value: &Value, pointer: &str, allow_inline: bool, issues: &mut Issues) {
    match value {
        Value::Object(values) => {
            for (key, child_value) in values {
                let p = child(pointer, key);
                if key.ends_with("_base64") && !child_value.is_null() {
                    validate_value(child_value, &p, allow_inline, issues);
                }
                validate(child_value, &p, allow_inline, issues);
            }
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                validate(value, &format!("{pointer}/{index}"), allow_inline, issues);
            }
        }
        _ => {}
    }
}

fn validate_value(value: &Value, pointer: &str, allow_inline: bool, issues: &mut Issues) {
    if let Some(text) = value.as_str() {
        if !(allow_inline && text.starts_with("data:image/png;base64,")) {
            issue(
                issues,
                "inline_resource_not_allowed",
                "Persisted script resources must use Blob references",
                pointer,
            );
        }
        return;
    }
    let Some(fields) = value.as_object() else {
        issue(
            issues,
            "invalid_blob_reference",
            "Blob reference must be an object",
            pointer,
        );
        return;
    };
    if fields.len() != 4
        || !["$blob", "media_type", "sha256", "size_bytes"]
            .iter()
            .all(|key| fields.contains_key(*key))
    {
        issue(
            issues,
            "invalid_blob_reference",
            "Blob reference fields are invalid",
            pointer,
        );
        return;
    }
    if value["$blob"]
        .as_str()
        .and_then(|s| s.parse::<Uuid>().ok())
        .is_none()
    {
        issue(
            issues,
            "invalid_blob_id",
            "Blob ID is invalid",
            child(pointer, "$blob"),
        );
    }
    if !value["sha256"].as_str().is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        issue(
            issues,
            "invalid_blob_hash",
            "Blob SHA-256 is invalid",
            child(pointer, "sha256"),
        );
    }
    if !nonempty(fields.get("media_type"), 255) {
        issue(
            issues,
            "invalid_blob_media_type",
            "Blob media type is invalid",
            child(pointer, "media_type"),
        );
    }
    if value["size_bytes"].as_u64().is_none() {
        issue(
            issues,
            "invalid_blob_size",
            "Blob size is invalid",
            child(pointer, "size_bytes"),
        );
    }
}
