use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use super::{Catalog, MODEL_VERSION};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/lineup_results.rs"]
mod tests;

const MODEL_V3: &str = "lineup-portrait-yolov8n-ppocrv5-v3";
const MODEL_V2: &str = "lineup-portrait-yolov8n-ppocrv5-v2";
const MODEL_V1: &str = "lineup-portrait-yolov8n-v1";

pub(super) fn validated(
    catalog: &Catalog,
    raw: &Value,
    catalog_version: &str,
    width: i32,
    height: i32,
) -> Option<Value> {
    let model = raw.get("model_version")?.as_str()?;
    if !matches!(model, MODEL_VERSION | MODEL_V3 | MODEL_V2 | MODEL_V1)
        || raw.get("catalog_version")?.as_str()? != catalog_version
    {
        return None;
    }
    let layout = raw.get("layout_valid")?.as_bool()?;
    if model == MODEL_V2 {
        let attack = raw.get("attack_side").unwrap_or(&Value::Null);
        if !matches!(attack.as_str(), Some("left" | "right")) && (layout || !attack.is_null()) {
            return None;
        }
    }
    let modern = matches!(model, MODEL_VERSION | MODEL_V3);
    let team_sizes = if modern {
        validate_teams(raw, layout, model == MODEL_VERSION)?
    } else {
        [0, 0]
    };
    let slots = raw.get("slots")?.as_array()?;
    if slots.len() != 12 {
        return None;
    }
    let mut checked = Vec::with_capacity(slots.len());
    for (index, slot) in slots.iter().enumerate() {
        let slot = slot.as_object()?;
        let side = if index < 6 { "attack" } else { "defense" };
        if slot.get("side")?.as_str()? != side || slot.get("index")?.as_u64()? != (index % 6) as u64
        {
            return None;
        }
        let img = student_id(catalog, slot.get("image_id")?)?;
        let ocr = student_id(catalog, slot.get("ocr_id")?)?;
        let text = slot.get("ocr_text")?.as_str()?;
        if text.chars().count() > 200 {
            return None;
        }
        let scores = [
            score(slot, "score")?,
            score(slot, "margin")?,
            score(slot, "ocr_score")?,
        ];
        let region = slot.get("box").unwrap_or(&Value::Null);
        if !region.is_null() && !valid_box(region, width, height) {
            return None;
        }
        let mut item = slot.clone();
        if modern {
            let present = slot.get("present")?.as_bool()?;
            if present != (index % 6 < team_sizes[index / 6])
                || present == region.is_null()
                || (!present && (img.is_some() || ocr.is_some()))
            {
                return None;
            }
            let ambiguous = if model == MODEL_VERSION {
                catalog.ambiguous(img, text)
            } else {
                Vec::new()
            };
            let (selected, agreed, evidence) =
                decision(present, layout, img, ocr, scores, &ambiguous);
            item.insert("ambiguous_ids".into(), json!(ambiguous));
            item.insert("selected_id".into(), json!(selected));
            item.insert("accepted".into(), json!(selected.is_some()));
            item.insert("agreed".into(), json!(agreed));
            item.insert("evidence".into(), json!(evidence));
        } else {
            item.insert(
                "agreed".into(),
                json!(
                    layout
                        && !region.is_null()
                        && img.is_some()
                        && img == ocr
                        && passes_dual(scores)
                ),
            );
        }
        checked.push(Value::Object(item));
    }
    let mut result = raw.clone();
    result["slots"] = Value::Array(checked);
    Some(result)
}

fn validate_teams(raw: &Value, layout: bool, v4: bool) -> Option<[usize; 2]> {
    let teams: Vec<_> = raw
        .get("teams")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()?;
    let hint = raw.get("layout_hint")?.as_str()?;
    let mode = raw.get("recognition_mode")?.as_str()?;
    if !matches!(
        hint,
        "auto" | "attack" | "defense" | "left_attack" | "right_attack"
    ) || !matches!(mode, "auto" | "portrait" | "text")
        || !matches!(
            teams.as_slice(),
            [] | ["attack"] | ["defense"] | ["attack", "defense"]
        )
        || layout == teams.is_empty()
    {
        return None;
    }
    if !teams.is_empty() {
        let matches = if matches!(hint, "attack" | "defense") {
            teams == [hint]
        } else {
            teams == ["attack", "defense"]
                && matches!(
                    raw.get("attack_side").and_then(Value::as_str),
                    Some("left" | "right")
                )
        };
        if !matches {
            return None;
        }
    }
    let mut sizes = [0, 0];
    if v4 {
        let values = match raw.get("team_sizes") {
            Some(value) => value.as_object()?,
            None if teams.is_empty() => return Some(sizes),
            None => return None,
        };
        if values.len() != teams.len() {
            return None;
        }
        for side in teams {
            let size = values.get(side)?.as_u64()?;
            if !(1..=6).contains(&size) {
                return None;
            }
            sizes[usize::from(side == "defense")] = size as usize;
        }
    } else {
        for side in teams {
            sizes[usize::from(side == "defense")] = 6;
        }
    }
    Some(sizes)
}

fn student_id(catalog: &Catalog, value: &Value) -> Option<Option<i64>> {
    if value.is_null() {
        return Some(None);
    }
    let id = value.as_i64()?;
    catalog.has_student(id).then_some(Some(id))
}

fn score(slot: &Map<String, Value>, name: &str) -> Option<f64> {
    slot.get(name)?.as_f64().filter(|value| value.is_finite())
}

fn valid_box(value: &Value, width: i32, height: i32) -> bool {
    let Some(values) = value.as_array() else {
        return false;
    };
    let [x, y, w, h] = values.as_slice() else {
        return false;
    };
    let (Some(x), Some(y), Some(w), Some(h)) = (x.as_i64(), y.as_i64(), w.as_i64(), h.as_i64())
    else {
        return false;
    };
    x >= 0 && y >= 0 && w > 0 && h > 0 && w <= i64::from(width) - x && h <= i64::from(height) - y
}

fn passes_dual([portrait, margin, text]: [f64; 3]) -> bool {
    portrait >= 0.72 && margin >= 0.08 && text >= 0.75
}

fn decision(
    present: bool,
    layout: bool,
    img: Option<i64>,
    ocr: Option<i64>,
    scores: [f64; 3],
    ambiguous: &[i64],
) -> (Option<i64>, bool, &'static str) {
    if !present {
        return (None, false, "absent");
    }
    let [portrait, margin, text] = scores;
    if ambiguous.len() > 1
        && !(ambiguous == [10098, 10099]
            && matches!(img, Some(10098 | 10099))
            && portrait >= 0.90
            && margin >= 0.15)
    {
        return (None, false, "unresolved");
    }
    match (img, ocr) {
        (Some(a), Some(b)) if a != b => (None, false, "conflict"),
        (Some(a), Some(_)) if layout && passes_dual(scores) => (Some(a), true, "dual"),
        (Some(a), None) if layout && portrait >= 0.80 && margin >= 0.10 => {
            (Some(a), false, "portrait_only")
        }
        (None, Some(b)) if layout && text >= 0.90 => (Some(b), false, "text_only"),
        _ => (None, false, "unresolved"),
    }
}

pub(super) fn attention(detail: &Value) -> &'static str {
    let annotation = &detail["annotation"];
    if annotation["state"] == "confirmed" {
        return "none";
    }
    match detail["state"].as_str() {
        Some("failure" | "timed_out") => return "runtime_failure",
        Some("success") => (),
        _ => return "none",
    }
    if !annotation.is_null() {
        return "unresolved";
    }
    let result = &detail["result"];
    if result["layout_valid"].as_bool() != Some(true) {
        return "layout_invalid";
    }
    let default_teams = [json!("attack"), json!("defense")];
    let teams = result
        .get("teams")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&default_teams);
    if teams.is_empty() {
        return "layout_invalid";
    }
    let explicit_review = !detail["review"].is_null();
    for side in teams {
        let Some(side @ ("attack" | "defense")) = side.as_str() else {
            return "layout_invalid";
        };
        let mut selected = BTreeSet::new();
        let size = result["team_sizes"][side].as_u64().unwrap_or(6).min(6) as usize;
        for index in 0..size {
            let position = index + if side == "defense" { 6 } else { 0 };
            let slot = &result["slots"][position];
            let id = if explicit_review {
                detail["review"][position].as_i64()
            } else if slot["accepted"].as_bool() == Some(true) {
                slot["selected_id"].as_i64()
            } else if slot["agreed"].as_bool() == Some(true) {
                slot["image_id"].as_i64()
            } else {
                None
            };
            if !id.is_some_and(|id| selected.insert(id)) {
                return if !explicit_review && slot["evidence"] == "conflict" {
                    "conflict"
                } else {
                    "unresolved"
                };
            }
        }
    }
    "none"
}

pub(super) fn usable(detail: &Value) -> Value {
    let annotation = &detail["annotation"];
    if annotation["state"] == "confirmed" {
        let teams = &annotation["teams"];
        let slots: Vec<_> = annotation["slots"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|slot| {
                let mut slot = slot.clone();
                slot["present"] = json!(true);
                slot["selected_id"] = slot["student_id"].clone();
                slot["accepted"] = json!(true);
                slot["box"] = slot["regions"][0]["box"].clone();
                slot
            })
            .collect();
        let keys: Vec<_> = ["attack", "defense"]
            .into_iter()
            .filter(|side| teams.get(*side).is_some())
            .collect();
        return json!({"teams": keys, "team_sizes": teams, "slots": slots, "layout_valid": true, "source":"annotation"});
    }
    if annotation.is_null() && detail["state"] == "success" {
        return detail["result"].clone();
    }
    Value::Null
}
