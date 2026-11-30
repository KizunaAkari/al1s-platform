use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(test)]
#[path = "../../../../../../../automation-tests/rust/task_media_projection.rs"]
mod tests;

#[derive(Serialize)]
pub(super) struct Detail {
    module_number: Option<u64>,
    script_name: Option<String>,
    step_number: Option<u64>,
    stage: Option<String>,
    title: Option<String>,
    message: Option<String>,
    pub(super) screenshot_id: Option<Uuid>,
    pub(super) screenshot_error: Option<String>,
    click_x: Option<f64>,
    click_y: Option<f64>,
    actual_score: Option<f64>,
    configured_threshold: Option<f64>,
    pub(super) recognition_geometry: Option<Value>,
}

impl Detail {
    fn from_result(result: &Value, module: &Value) -> Self {
        let diagnosis = &result["failure_diagnosis"];
        let click = &diagnosis["click"];
        let recognition = &diagnosis["recognition"];
        Self {
            module_number: positive(&module["module_index"]),
            script_name: text(&module["script_name"], 512)
                .or_else(|| text(&module["definition_key"], 512)),
            step_number: positive(&result["failed_step"]["number"]),
            stage: text(&diagnosis["stage"], 512),
            title: text(&diagnosis["title"], 512),
            message: text(&diagnosis["message"], 512).or_else(|| text(&result["error"], 512)),
            screenshot_id: id(&result["failure_screenshot"]["artifact_id"]),
            screenshot_error: text(&result["failure_screenshot_error"], 512),
            click_x: finite(&click["x"]),
            click_y: finite(&click["y"]),
            actual_score: finite(&recognition["actual_score"]),
            configured_threshold: finite(&recognition["configured_threshold"]),
            recognition_geometry: None,
        }
    }

    fn visible(&self) -> bool {
        self.module_number.is_some()
            || self.script_name.is_some()
            || self.step_number.is_some()
            || self.stage.is_some()
            || self.title.is_some()
            || self.message.is_some()
            || self.screenshot_id.is_some()
            || self.screenshot_error.is_some()
            || self.click_x.is_some()
            || self.click_y.is_some()
            || self.actual_score.is_some()
            || self.configured_threshold.is_some()
    }
}

pub(super) fn details(diagnostic: &Value) -> Vec<Detail> {
    if !diagnostic.is_object() {
        return Vec::new();
    }
    if let Some(modules) = diagnostic["modules"].as_array() {
        modules
            .iter()
            .take(100)
            .filter_map(|module| {
                let result = module.get("result").filter(|result| result.is_object())?;
                (result["success"].as_bool() != Some(true))
                    .then(|| Detail::from_result(result, module))
            })
            .collect()
    } else {
        let detail = Detail::from_result(diagnostic, &Value::Null);
        detail.visible().then_some(detail).into_iter().collect()
    }
}

#[derive(Serialize)]
pub(in crate::media) struct Capture {
    pub artifact_id: Uuid,
    file_name: String,
}

pub(super) fn captures(diagnostic: &Value) -> Vec<Capture> {
    capture_entries(diagnostic)
        .into_iter()
        .map(|(artifact_id, name)| Capture {
            artifact_id,
            file_name: name.chars().take(255).collect(),
        })
        .collect()
}

pub(in crate::media) fn capture_ids(diagnostic: &Value) -> impl Iterator<Item = Uuid> + '_ {
    capture_entries(diagnostic)
        .into_iter()
        .map(|(artifact_id, _)| artifact_id)
}

fn capture_entries(diagnostic: &Value) -> Vec<(Uuid, &str)> {
    let mut captures: Vec<(Uuid, &str)> = Vec::new();
    let mut found: HashMap<Uuid, usize> = HashMap::new();
    let mut pending = vec![diagnostic];
    for _ in 0..4_000_000 {
        let Some(value) = pending.pop() else {
            break;
        };
        if captures.len() >= 256 * 1002 {
            break;
        }
        match value {
            Value::Object(object) if value["artifact_kind"] == "screenshot" => {
                let Some(artifact_id) = id(&value["artifact_id"]) else {
                    continue;
                };
                let file_name = object
                    .get("file_name")
                    .and_then(Value::as_str)
                    .unwrap_or("screenshot.png");
                if let Some(idx) = found.get(&artifact_id) {
                    captures[*idx].1 = file_name;
                } else {
                    found.insert(artifact_id, captures.len());
                    captures.push((artifact_id, file_name));
                }
            }
            Value::Object(object) => pending.extend(object.values().rev()),
            Value::Array(items) => pending.extend(items.iter().rev()),
            _ => {}
        }
    }
    // Earlier reports used failure_screenshot without artifact_kind.
    let mut remember_legacy = |result: &Value| {
        let Some(artifact_id) = id(&result["failure_screenshot"]["artifact_id"]) else {
            return;
        };
        if let std::collections::hash_map::Entry::Vacant(entry) = found.entry(artifact_id) {
            entry.insert(captures.len());
            captures.push((artifact_id, "screenshot.png"));
        }
    };
    if let Some(modules) = diagnostic["modules"].as_array() {
        for result in modules
            .iter()
            .take(100)
            .filter_map(|module| module.get("result"))
            .filter(|result| result.is_object() && result["success"] != true)
        {
            remember_legacy(result);
        }
    } else {
        remember_legacy(diagnostic);
    }
    captures
}

fn id(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}
fn positive(value: &Value) -> Option<u64> {
    value.as_u64().filter(|&n| n > 0)
}
fn text(value: &Value, max: usize) -> Option<String> {
    value
        .as_str()
        .filter(|value| !value.is_empty())
        .map(|value| value.chars().take(max).collect())
}
fn finite(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite())
}
fn bounded(value: &Value, min: f64, max: f64) -> Option<f64> {
    finite(value).filter(|v| (min..=max).contains(v))
}

#[derive(Default)]
pub(super) struct FrozenEvidence {
    pub recognition: Vec<Value>,
    pub contexts: Vec<Value>,
    pub geometries: HashMap<Uuid, Value>,
}

fn ordered_definitions(manifest: &Value) -> Option<Vec<&str>> {
    let items = manifest["modules"].as_array()?;
    if !(1..=1000).contains(&items.len()) {
        return None;
    }
    let mut positions = BTreeMap::new();
    for item in items {
        let pos = item["position"].as_u64()?;
        let key = item["definition_key"].as_str()?;
        if positions.insert(pos, key).is_some() {
            return None;
        }
    }
    Some(positions.into_values().collect())
}

pub(super) fn frozen_evidence(manifest: &Value, diagnostic: &Value) -> FrozenEvidence {
    let mut evidence = FrozenEvidence::default();
    let Some(keys) = ordered_definitions(manifest) else {
        return evidence;
    };
    let definitions = &manifest["definitions"];
    if !definitions.is_object() {
        return evidence;
    }
    let reports = diagnostic["modules"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(diagnostic));
    for report in reports.iter().take(100).filter(|report| report.is_object()) {
        let result = report.get("result").unwrap_or(report);
        if !result.is_object() || result["success"] == true {
            continue;
        }
        let Some(number) = positive(&report["module_index"]) else {
            continue;
        };
        let Some(key) = usize::try_from(number - 1)
            .ok()
            .and_then(|index| keys.get(index))
            .copied()
        else {
            continue;
        };
        if report["definition_key"] != key {
            continue;
        }
        let module = &definitions[key];
        if !module.is_object() {
            continue;
        }
        if let Some(mut item) = recognition(module, result, None) {
            item["module_number"] = json!(number);
            evidence.recognition.push(item);
        }
        evidence.contexts.extend(context(number, module, result));
        if let Some((id, value)) = geometry(module, result) {
            evidence.geometries.insert(id, value);
        }
    }
    evidence
}

fn indexed<'a>(module: &'a Value, key: &str, index: &Value) -> Option<(usize, &'a Value)> {
    let index = usize::try_from(index.as_u64()?).ok()?;
    Some((index, module[key].as_array()?.get(index)?))
}

fn script(module: &Value) -> String {
    text(&module["script_name"], 200).unwrap_or_else(|| "脚本".to_owned())
}

fn rule_name(module: &Value, index: &Value) -> Option<String> {
    let (index, rule) = indexed(module, "independent_rules", index)?;
    if !rule.is_object() {
        return None;
    }
    Some(text(&rule["name"], 200).unwrap_or_else(|| format!("独立规则 {}", index + 1)))
}

pub(crate) fn quick_failure_detail(definition: &Value, diagnostic: &Value) -> Option<Value> {
    let manifest = &definition["manifest"];
    let key = diagnostic["definition_key"].as_str()?;
    let module = manifest["definitions"]
        .get(key)
        .filter(|module| module.is_object())?;
    let selected = manifest["debug_step_number"]
        .as_u64()
        .filter(|n| (1..=1000).contains(n));
    recognition(module, diagnostic, selected)
}

fn recognition(module: &Value, result: &Value, selected: Option<u64>) -> Option<Value> {
    let raw = result.get("recognition_failure")?.as_object()?;
    let (index, _) = indexed(module, "steps", raw.get("step_index")?)?;
    let stage = raw.get("stage")?.as_str()?;
    let algorithm = raw.get("algorithm")?.as_str()?;
    if !matches!(stage, "recognition" | "click_target" | "post_assertion")
        || !matches!(algorithm, "TemplateMatch" | "OCR")
    {
        return None;
    }
    let rule = match raw.get("rule_index") {
        Some(index) => Some(rule_name(module, index)?),
        None => None,
    };
    let value = &result["recognition_failure"];
    Some(
        json!({"step_number":selected.unwrap_or(index as u64+1),"script_name":script(module),
        "rule_name":rule,"stage":stage,"algorithm":algorithm,
        "best_score":bounded(&value["best_score"],-1.0,1.0),"threshold":bounded(&value["threshold"],0.0,1.0),
        "consecutive_misses":value["consecutive_misses"].as_u64().filter(|&n|n<=1_000_000),
        "timeout_seconds":bounded(&value["timeout_seconds"],0.0,86_400.0),
        "elapsed_seconds":bounded(&value["elapsed_seconds"],0.0,86_400.0)}),
    )
}

fn context(number: u64, module: &Value, result: &Value) -> Option<Value> {
    let raw = &result["execution_failure"];
    if !raw.is_null() && !raw.is_object() {
        return None;
    }
    let failed = &result["failed_step"];
    let step = if raw.is_object() {
        let index = &raw["step_index"];
        if index.is_null() {
            None
        } else {
            Some(indexed(module, "steps", index)?.0 + 1)
        }
    } else if !failed["index"].is_null() {
        Some(indexed(module, "steps", &failed["index"])?.0 + 1)
    } else if failed["number"].as_i64().is_some() || failed["number"].as_u64().is_some() {
        let n = usize::try_from(failed["number"].as_u64()?).ok()?;
        if n == 0 || n > module["steps"].as_array()?.len() {
            return None;
        }
        Some(n)
    } else {
        None
    };
    let rule = if let Some(index) = raw.get("rule_index") {
        step?;
        Some(rule_name(module, index)?)
    } else {
        None
    };
    Some(
        json!({"module_number":number,"script_name":script(module),"step_number":step,
        "rule_name":rule,"timeout_seconds":bounded(&raw["timeout_seconds"],0.0,86_400.0),
        "elapsed_seconds":bounded(&raw["elapsed_seconds"],0.0,86_400.0)}),
    )
}

fn parameters(value: &Value) -> &Value {
    if value["parameters"].is_object() {
        &value["parameters"]
    } else {
        value
    }
}

fn rectangle(value: &Value) -> Option<Value> {
    let x = bounded(&value["x"], 0.0, 32768.0)?;
    let y = bounded(&value["y"], 0.0, 32768.0)?;
    let w = bounded(&value["width"], 0.0, 32768.0)?;
    let h = bounded(&value["height"], 0.0, 32768.0)?;
    (w > 0.0 && h > 0.0).then(|| json!({"x":x,"y":y,"width":w,"height":h}))
}

fn size(value: &Value) -> Option<Value> {
    let w = positive(&value["width"]).filter(|&n| n <= 32768)?;
    let h = positive(&value["height"]).filter(|&n| n <= 32768)?;
    Some(json!({"width":w,"height":h}))
}

fn geometry(module: &Value, result: &Value) -> Option<(Uuid, Value)> {
    let raw = &result["recognition_failure"];
    let failed = &result["failed_step"];
    let index = raw.get("step_index").unwrap_or(&failed["index"]);
    let (_, step) = indexed(module, "steps", index)?;
    let config = parameters(if let Some(rule) = raw.get("rule_index") {
        indexed(module, "independent_rules", rule)?.1
    } else {
        step
    });
    let (template, search) =
        if raw["stage"] == "post_assertion" || result["error_type"] == "PostAssertionFailed" {
            let config = parameters(&config["post_assertion"]);
            (&config["template_rect"], &config["search_region"])
        } else if raw["stage"] == "click_target" && !config["click_template_rect"].is_null() {
            (
                &config["click_template_rect"],
                if config["execution_mode"] == "image_center" {
                    &Value::Null
                } else {
                    &config["click_search_region"]
                },
            )
        } else {
            (&config["template_rect"], &config["search_region"])
        };
    let image = id(&result["failure_screenshot"]["artifact_id"])?;
    let evidence = &result["failure_diagnosis"]["recognition"];
    let score = bounded(&evidence["actual_score"], -1.0, 1.0);
    let threshold = bounded(&evidence["configured_threshold"], 0.0, 1.0);
    Some((
        image,
        json!({"template_rect":rectangle(template),"search_region":rectangle(search),
        "basis_size":size(&parameters(&module["target"])["screen_size"]),
        "match_rect":rectangle(&evidence["best_box"]),"match_size":size(&evidence["screen_size"]),
        "match_score":score,"match_threshold":threshold,"match_passed":score.zip(threshold).map(|(s,t)|s>=t)}),
    ))
}
