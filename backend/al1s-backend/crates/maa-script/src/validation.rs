mod actions;
mod resources;
mod rules;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::compiler::{child, text};

type Object = Map<String, Value>;
const MAX_RUNTIME: f64 = 14_400.0;
const MAX_STEPS: usize = 1_000;

#[derive(Debug, Serialize, Eq, PartialEq)]
pub struct ValidationIssue {
    pub code: &'static str,
    pub message: &'static str,
    pub pointer: String,
}

#[derive(Debug, Serialize)]
pub struct Validation {
    pub script_type: Option<&'static str>,
    pub issues: Vec<ValidationIssue>,
}

impl Validation {
    pub fn valid(&self) -> bool {
        self.issues.is_empty()
    }
}

type Issues = Vec<ValidationIssue>;

fn issue(
    issues: &mut Issues,
    code: &'static str,
    message: &'static str,
    pointer: impl Into<String>,
) {
    issues.push(ValidationIssue {
        code,
        message,
        pointer: pointer.into(),
    });
}

pub fn validate_script_document(document: &Value, allow_inline: bool) -> Validation {
    let mut issues = Vec::new();
    let Some(root) = document.as_object() else {
        issue(
            &mut issues,
            "invalid_script",
            "Script must be an object",
            "",
        );
        return Validation {
            script_type: None,
            issues,
        };
    };
    validate_top_level(document, root, &mut issues);
    let script_type = match mode(root, "script_type", "standard") {
        Some("standard") => Some("standard"),
        Some("module_start") => Some("module_start"),
        Some("module_process") => Some("module_process"),
        Some("module_end") => Some("module_end"),
        _ => {
            issue(
                &mut issues,
                "unsupported_script_type",
                "Script type is not supported",
                "/script_type",
            );
            None
        }
    };
    let steps = match document["steps"].as_array() {
        Some(steps) => {
            if steps.len() > MAX_STEPS {
                issue(
                    &mut issues,
                    "too_many_steps",
                    "A script can contain at most 1000 steps",
                    "/steps",
                );
            }
            steps.as_slice()
        }
        None => {
            issue(
                &mut issues,
                "invalid_steps",
                "Steps must be an array",
                "/steps",
            );
            &[]
        }
    };
    resources::forbidden(document, "", &mut issues);
    resources::validate(document, "", allow_inline, &mut issues);
    for (index, step) in steps.iter().enumerate() {
        let path = format!("/steps/{index}");
        let Some(step) = step.as_object() else {
            issue(&mut issues, "invalid_step", "Step must be an object", path);
            continue;
        };
        let action = text(step, "action");
        actions::validate(step, action, &path, &mut issues);
        if matches!(action, Some("tap" | "swipe" | "recognize_execute"))
            && document["target"].get("screen_size").is_none()
        {
            issue(
                &mut issues,
                "native_screen_size_required",
                "Coordinate actions require an original screenshot size",
                "/target/screen_size",
            );
        }
        rules::step(step, index, steps.len(), &path, &mut issues);
        number(
            step,
            "timeout_seconds",
            &path,
            &mut issues,
            0.1,
            MAX_RUNTIME,
            false,
        );
    }
    lifecycle(document, steps, script_type, &mut issues);
    rules::popups(&document["global_popups"], steps.len(), &mut issues);
    Validation {
        script_type,
        issues,
    }
}

fn validate_top_level(document: &Value, root: &Object, issues: &mut Issues) {
    let fields = [
        "cleanup_on_finish",
        "global_popups",
        "script_type",
        "steps",
        "target",
        "version",
    ];
    let mut unknown: Vec<_> = root
        .keys()
        .filter(|key| !fields.contains(&key.as_str()))
        .collect();
    unknown.sort_unstable();
    for key in unknown {
        issue(
            issues,
            "unknown_script_field",
            "Script field is not supported",
            child("", key),
        );
    }
    if document["version"].as_f64() != Some(2.0) {
        issue(
            issues,
            "unsupported_script_schema",
            "Script version must be 2",
            "/version",
        );
    }
    let Some(target) = document["target"].as_object() else {
        issue(
            issues,
            "invalid_target",
            "Script target must be an object",
            "/target",
        );
        return;
    };
    if !nonempty(target.get("application_package"), 255) {
        issue(
            issues,
            "invalid_application_package",
            "Script target must contain an application package",
            "/target/application_package",
        );
    }
    if let Some(size) = target.get("screen_size") {
        let dimensions = size
            .as_object()
            .filter(|fields| fields.len() == 2)
            .and_then(|s| {
                let w = s.get("width")?.as_i64()?;
                let h = s.get("height")?.as_i64()?;
                ((1..=8192).contains(&w) && (1..=8192).contains(&h) && w * h <= 16_777_216)
                    .then_some((w as f64, h as f64))
            });
        match dimensions {
            Some((w, h)) => coordinates(document, w, h, "", issues),
            None => issue(
                issues,
                "invalid_screen_size",
                "Screen size must contain bounded integer width and height",
                "/target/screen_size",
            ),
        }
    }
}

fn coordinates(value: &Value, width: f64, height: f64, pointer: &str, issues: &mut Issues) {
    fn point_outside(value: &Value, pair: (&str, &str), width: f64, height: f64) -> bool {
        match (value[pair.0].as_f64(), value[pair.1].as_f64()) {
            (Some(x), Some(y)) => !(0.0 <= x && x < width && 0.0 <= y && y < height),
            _ => false,
        }
    }
    fn check_points(
        value: &Value,
        fields: &[(&str, &str)],
        width: f64,
        height: f64,
        pointer: &str,
        issues: &mut Issues,
    ) {
        if fields
            .iter()
            .any(|pair| point_outside(value, *pair, width, height))
        {
            issue(
                issues,
                "coordinate_out_of_screen",
                "Point exceeds the bound native screen",
                pointer,
            );
        }
    }
    let click = &[("x", "y")];
    let swipe = &[("x1", "y1"), ("x2", "y2")];
    match value {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                coordinates(item, width, height, &format!("{pointer}/{index}"), issues);
            }
        }
        Value::Object(fields) => {
            match text(fields, "action") {
                Some("tap") => check_points(value, click, width, height, pointer, issues),
                Some("swipe") => check_points(value, swipe, width, height, pointer, issues),
                _ => {}
            }
            for (name, item) in fields {
                let p = child(pointer, name);
                if item.is_object() {
                    match name.as_str() {
                        "click" => check_points(item, click, width, height, &p, issues),
                        "swipe" => check_points(item, swipe, width, height, &p, issues),
                        "template_rect"
                        | "preview_rect"
                        | "click_template_rect"
                        | "search_region"
                        | "click_search_region"
                        | "region" => {
                            let r = (
                                item["x"].as_f64(),
                                item["y"].as_f64(),
                                item["width"].as_f64(),
                                item["height"].as_f64(),
                            );
                            if let (Some(x), Some(y), Some(w), Some(h)) = r {
                                if !(0.0 <= x
                                    && x < width
                                    && 0.0 <= y
                                    && y < height
                                    && w > 0.0
                                    && h > 0.0
                                    && x + w <= width
                                    && y + h <= height)
                                {
                                    issue(
                                        issues,
                                        "coordinate_out_of_screen",
                                        "Region exceeds the bound native screen",
                                        &p,
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
                coordinates(item, width, height, &p, issues);
            }
        }
        _ => {}
    }
}

fn lifecycle(document: &Value, steps: &[Value], script_type: Option<&str>, issues: &mut Issues) {
    if script_type == Some("module_start") {
        if steps.first().and_then(|step| step["action"].as_str()) != Some("start") {
            issue(
                issues,
                "start_script_missing_start",
                "Start module must begin with the start action",
                "/steps/0",
            );
        }
        if !steps.iter().any(|step| step["action"] == "launch_app") {
            issue(
                issues,
                "start_script_missing_launch",
                "Start module must launch the application",
                "/steps",
            );
        }
        return;
    }
    let Some(kind @ ("module_process" | "module_end")) = script_type else {
        return;
    };
    for (index, step) in steps.iter().enumerate() {
        let action = step["action"].as_str();
        let path = format!("/steps/{index}/action");
        if kind == "module_process" && matches!(action, Some("start" | "launch_app" | "cleanup")) {
            issue(
                issues,
                "process_script_lifecycle_action",
                "Process module cannot start or clean up the application",
                path,
            );
        } else if kind == "module_end" && matches!(action, Some("start" | "launch_app")) {
            issue(
                issues,
                "end_script_lifecycle_action",
                "End module cannot contain start or launch actions",
                path,
            );
        }
    }
    if kind == "module_process" && document["cleanup_on_finish"].as_bool() == Some(true) {
        issue(
            issues,
            "process_script_cleanup_flag",
            "Process module cannot request final cleanup",
            "/cleanup_on_finish",
        );
    }
}

fn mode<'a>(obj: &'a Object, key: &str, default: &'a str) -> Option<&'a str> {
    obj.get(key).map_or(Some(default), Value::as_str)
}

fn nonempty(value: Option<&Value>, max: usize) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= max)
}

fn string(
    obj: &Object,
    field: &str,
    pointer: &str,
    issues: &mut Issues,
    max: usize,
    required: bool,
) {
    let value = obj.get(field);
    let valid = if required {
        nonempty(value, max)
    } else {
        value.is_none_or(|v| v.is_null() || v.as_str().is_some_and(|s| s.chars().count() <= max))
    };
    if !valid {
        issue(
            issues,
            "invalid_string_parameter",
            "String parameter is invalid",
            child(pointer, field),
        );
    }
}

fn number(
    obj: &Object,
    field: &str,
    pointer: &str,
    issues: &mut Issues,
    min: f64,
    max: f64,
    required: bool,
) {
    let value = obj.get(field).filter(|v| !v.is_null());
    if (required || value.is_some())
        && !value
            .and_then(Value::as_f64)
            .is_some_and(|v| (min..=max).contains(&v))
    {
        issue(
            issues,
            "invalid_numeric_parameter",
            "Numeric parameter is invalid",
            child(pointer, field),
        );
    }
}

fn integer(
    obj: &Object,
    field: &str,
    pointer: &str,
    issues: &mut Issues,
    min: i64,
    max: i64,
    required: bool,
) {
    let value = obj.get(field).filter(|v| !v.is_null());
    if (required || value.is_some())
        && !value
            .and_then(Value::as_i64)
            .is_some_and(|v| (min..=max).contains(&v))
    {
        issue(
            issues,
            "invalid_integer_parameter",
            "Integer parameter is invalid",
            child(pointer, field),
        );
    }
}

fn bool_field(obj: &Object, field: &str, pointer: &str, issues: &mut Issues) {
    if obj.get(field).is_some_and(|v| !v.is_boolean()) {
        issue(
            issues,
            "invalid_boolean_parameter",
            "Boolean parameter is invalid",
            child(pointer, field),
        );
    }
}

fn coordinates_field(
    obj: &Object,
    field: &str,
    pointer: &str,
    issues: &mut Issues,
    rectangle: bool,
) {
    let Some(value) = obj.get(field).filter(|v| !v.is_null()) else {
        return;
    };
    let path = child(pointer, field);
    let keys: &[&str] = if rectangle {
        &["x", "y", "width", "height"]
    } else {
        &["x", "y"]
    };
    let coordinates = value
        .as_object()
        .filter(|v| v.len() == keys.len() && keys.iter().all(|key| v.contains_key(*key)));
    if let Some(coordinates) = coordinates {
        for key in keys {
            integer(
                coordinates,
                key,
                &path,
                issues,
                i64::from(matches!(*key, "width" | "height")),
                100_000,
                true,
            );
        }
    } else if rectangle {
        issue(issues, "invalid_rectangle", "Rectangle is invalid", path);
    } else {
        issue(issues, "invalid_point", "Point is invalid", path);
    }
}

fn rect(obj: &Object, field: &str, pointer: &str, issues: &mut Issues) {
    coordinates_field(obj, field, pointer, issues, true);
}

fn point(obj: &Object, field: &str, pointer: &str, issues: &mut Issues) {
    coordinates_field(obj, field, pointer, issues, false);
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::String(v) => !v.is_empty(),
        Value::Array(v) => !v.is_empty(),
        Value::Object(v) => !v.is_empty(),
        Value::Number(v) => v.as_f64() != Some(0.0),
    }
}
