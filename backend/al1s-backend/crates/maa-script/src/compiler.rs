use std::collections::{BTreeSet, HashMap};
use std::fmt;

use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::manifest_hash;

pub struct ScriptVersion<'a> {
    pub script_id: Uuid,
    pub version_id: Uuid,
    pub manifest: &'a Value,
    pub manifest_hash: &'a str,
}

pub struct BlobReference {
    pub json_pointer: String,
    pub blob_id: Uuid,
    pub resource_role: String,
}

impl BlobReference {
    pub fn resource_key(&self) -> String {
        format!("maa/{}/{}", self.blob_id, self.resource_role)
    }
}

#[derive(Debug, PartialEq)]
pub struct CompiledScript {
    pub definition: Value,
    pub provider_keys: Vec<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompileError {
    ManifestHashMismatch,
    InvalidStep,
    InvalidAction,
    HandlerUnavailable,
    MissingResource,
    InvalidResource,
    MissingRecovery,
    InvalidRecovery,
    InvalidRule,
}

impl CompileError {
    pub fn code(self) -> &'static str {
        match self {
            Self::ManifestHashMismatch => "maa_script_manifest_hash_mismatch",
            Self::InvalidStep => "maa_step_invalid",
            Self::InvalidAction => "maa_action_invalid",
            Self::HandlerUnavailable => "maa_action_handler_unavailable",
            Self::MissingResource => "maa_resource_closure_missing",
            Self::InvalidResource => "maa_resource_invalid",
            Self::MissingRecovery => "maa_recovery_definition_missing",
            Self::InvalidRecovery => "maa_recovery_definition_invalid",
            Self::InvalidRule => "maa_independent_rule_invalid",
        }
    }
}

impl fmt::Display for CompileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for CompileError {}

pub fn compile(
    version: ScriptVersion<'_>,
    refs: &[BlobReference],
    script_name: Option<&str>,
    recovery_keys: &HashMap<Uuid, String>,
) -> Result<CompiledScript, CompileError> {
    if manifest_hash(version.manifest) != version.manifest_hash {
        return Err(CompileError::ManifestHashMismatch);
    }
    let bindings: HashMap<_, _> = refs
        .iter()
        .map(|item| (item.json_pointer.as_str(), item.resource_key()))
        .collect();
    let mut compiler = Compiler {
        bindings,
        recovery_keys,
        providers: BTreeSet::from(["maa"]),
    };
    let steps = version
        .manifest
        .get("steps")
        .map(|value| value.as_array().ok_or(CompileError::InvalidStep))
        .transpose()?;
    let steps: Vec<_> = steps
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, step)| compiler.step(index, step))
        .collect::<Result<_, _>>()?;
    let popups = match version.manifest.get("global_popups") {
        Some(value) => compiler.value(value, "/global_popups")?,
        None => json!([]),
    };
    for rule in popups.as_array().ok_or(CompileError::InvalidRule)? {
        let rule = rule.as_object().ok_or(CompileError::InvalidRule)?;
        if rule.get("enabled").and_then(Value::as_bool) != Some(false)
            && text(rule, "recognition_mode") == Some("text")
        {
            compiler.providers.insert("ocr");
        }
    }
    let script_id = version.script_id.to_string();
    let script_name = script_name
        .filter(|name| !name.is_empty())
        .unwrap_or(&script_id);
    Ok(CompiledScript {
        definition: json!({
            "schema_version": 1,
            "compiler_version": "maa-registered-actions-v2",
            "script_version_id": version.version_id.to_string(),
            "script_name": script_name.trim(),
            "source_manifest_hash": version.manifest_hash,
            "script_type": version.manifest.get("script_type").cloned().unwrap_or(json!("standard")),
            "target": version.manifest.get("target").cloned().unwrap_or(json!({})),
            "steps": steps,
            "independent_rules": popups,
            "cleanup_on_finish": version.manifest.get("cleanup_on_finish").and_then(Value::as_bool) == Some(true),
        }),
        provider_keys: compiler.providers.into_iter().collect(),
    })
}

struct Compiler<'a> {
    bindings: HashMap<&'a str, String>,
    recovery_keys: &'a HashMap<Uuid, String>,
    providers: BTreeSet<&'static str>,
}

pub(crate) const RECOGNITION: &[&str] = &[
    "recognize_execute",
    "wait_click",
    "wait_image",
    "wait_text",
    "click_text",
    "smart_swipe",
];
pub(crate) const SYSTEM_KEY: &[&str] = &["back", "home", "task_view"];

fn handler_group(action: &str) -> Result<&'static str, CompileError> {
    match action {
        "back" | "home" | "task_view" | "launch_app" | "recognize_execute" | "smart_swipe"
        | "wait" | "wait_click" | "wait_image" | "tap" | "swipe" | "wait_text" | "click_text" => {
            Ok("pipeline")
        }
        "cleanup" | "course_schedule" | "feedback" | "start" | "screenshot" | "wait_random" => {
            Ok("registered")
        }
        _ => Err(CompileError::HandlerUnavailable),
    }
}

impl Compiler<'_> {
    fn step(&mut self, index: usize, value: &Value) -> Result<Value, CompileError> {
        let step = value.as_object().ok_or(CompileError::InvalidStep)?;
        let action = text(step, "action").ok_or(CompileError::InvalidAction)?;
        let group = handler_group(action)?;
        if matches!(action, "wait_text" | "click_text")
            || (action == "recognize_execute" && text(step, "recognition_mode") == Some("text"))
        {
            self.providers.insert("ocr");
        }
        let pointer = format!("/steps/{index}");
        let recognition = RECOGNITION.contains(&action);
        let system = SYSTEM_KEY.contains(&action);
        let mut parameters = Map::new();
        for (key, value) in step {
            let skip = match key.as_str() {
                "action" | "failure_retry" | "post_assertion" | "skip_condition"
                | "region_previews" => true,
                "wait_after_execution_seconds" => recognition || system,
                "wait_before_execution_seconds" => system,
                "consecutive_match_count" => action == "wait_image",
                _ => false,
            };
            if !skip {
                parameters.insert(key.to_owned(), self.value(value, &child(&pointer, key))?);
            }
        }
        let wrappers = self.wrappers(action, step, &pointer)?;
        Ok(json!({
            "step_index": index + 1,
            "action_id": action,
            "handler_id": format!("maa.{group}.{action}"),
            "parameters": parameters,
            "wrappers": wrappers
        }))
    }

    fn wrappers(
        &mut self,
        action: &str,
        step: &Map<String, Value>,
        pointer: &str,
    ) -> Result<Vec<Value>, CompileError> {
        let mut result = Vec::new();
        if action == "wait_image" {
            if let Some(count) = step.get("consecutive_match_count").and_then(Value::as_i64) {
                if count > 1 {
                    result.push(wrapper(
                        "wait_image_stability",
                        "wait_image_stability",
                        json!({
                            "consecutive_match_count": count
                        }),
                    ));
                }
            }
        }
        if action == "recognize_execute" && text(step, "execution_mode") == Some("match_center") {
            result.push(wrapper(
                "recognize_match_center",
                "recognize_match_center",
                json!({}),
            ));
        }
        if let Some(skip) = enabled(step, "skip_condition") {
            let mode = skip
                .get("mode")
                .map(|v| v.as_str())
                .unwrap_or(Some("numeric"));
            if mode == Some("numeric") {
                self.providers.insert("ocr");
            }
            let handler = match mode {
                Some("recognition_failure" | "execution_failure") => "failure_skip",
                _ => "conditional_skip",
            };
            result.push(wrapper(
                "conditional_skip",
                handler,
                self.value(skip, &format!("{pointer}/skip_condition"))?,
            ));
        }
        if let Some(assertion) = enabled(step, "post_assertion") {
            let handler =
                if assertion.get("recognition_mode").and_then(Value::as_str) == Some("text") {
                    self.providers.insert("ocr");
                    "post_assertion_text"
                } else {
                    "post_assertion"
                };
            result.push(wrapper(
                "post_assertion",
                handler,
                self.value(assertion, &format!("{pointer}/post_assertion"))?,
            ));
        }
        if let Some(retry) = enabled(step, "failure_retry") {
            let id = retry
                .get("process_script_id")
                .and_then(Value::as_str)
                .and_then(|raw| raw.parse::<Uuid>().ok())
                .ok_or(CompileError::InvalidRecovery)?;
            let key = self
                .recovery_keys
                .get(&id)
                .ok_or(CompileError::MissingRecovery)?;
            let max_retries = retry
                .get("max_retries")
                .and_then(Value::as_i64)
                .ok_or(CompileError::InvalidRecovery)?;
            result.push(wrapper(
                "failure_retry",
                "failure_retry",
                json!({
                    "max_retries": max_retries, "recovery_definition_key": key
                }),
            ));
        }
        let after = step.get("wait_after_execution_seconds");
        if RECOGNITION.contains(&action) && positive(after) {
            result.push(wrapper(
                "wait_after_execution",
                "wait_after_execution",
                json!({"seconds": after}),
            ));
        }
        if SYSTEM_KEY.contains(&action) {
            let before = step.get("wait_before_execution_seconds");
            if positive(before) || positive(after) {
                result.push(wrapper(
                    "system_key_wait",
                    "system_key_wait",
                    json!({
                        "before_seconds": nonzero_or_zero(before),
                        "after_seconds": nonzero_or_zero(after)
                    }),
                ));
            }
        }
        Ok(result)
    }

    fn value(&self, value: &Value, pointer: &str) -> Result<Value, CompileError> {
        match value {
            Value::Object(fields) => {
                if let Some(blob) = fields.get("$blob") {
                    let key = self
                        .bindings
                        .get(pointer)
                        .ok_or(CompileError::MissingResource)?;
                    let blob = blob.as_str().ok_or(CompileError::InvalidResource)?;
                    for field in ["media_type", "sha256", "size_bytes"] {
                        if !fields.contains_key(field) {
                            return Err(CompileError::InvalidResource);
                        }
                    }
                    return Ok(json!({
                        "$resource": key, "blob_id": blob, "media_type": fields["media_type"],
                        "sha256": fields["sha256"], "size_bytes": fields["size_bytes"],
                    }));
                }
                fields
                    .iter()
                    .map(|(key, item)| {
                        Ok((key.to_owned(), self.value(item, &child(pointer, key))?))
                    })
                    .collect::<Result<Map<_, _>, _>>()
                    .map(Value::Object)
            }
            Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(index, item)| self.value(item, &format!("{pointer}/{index}")))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array),
            _ => Ok(value.clone()),
        }
    }
}

pub(crate) fn text<'a>(value: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn enabled<'a>(step: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    step.get(key)
        .filter(|value| value.get("enabled").and_then(Value::as_bool) == Some(true))
}

fn positive(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_f64)
        .is_some_and(|number| number > 0.0)
}

fn nonzero_or_zero(value: Option<&Value>) -> Value {
    value
        .filter(|v| v.as_f64().is_some_and(|n| n != 0.0))
        .cloned()
        .unwrap_or(json!(0))
}

fn wrapper(kind: &str, handler: &str, parameters: Value) -> Value {
    json!({"kind": kind, "handler_id": format!("maa.wrapper.{handler}"), "parameters": parameters})
}

pub(crate) fn child(pointer: &str, key: &str) -> String {
    format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"))
}
