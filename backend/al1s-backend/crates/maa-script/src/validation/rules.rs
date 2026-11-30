use serde_json::Value;
use uuid::Uuid;

use super::actions::click;
use super::{
    Issues, MAX_RUNTIME, Object, bool_field, child, integer, issue, mode, nonempty, number, point,
    rect, string, text, truthy,
};

pub(super) fn step(step: &Object, index: usize, count: usize, pointer: &str, issues: &mut Issues) {
    skip(step, index, count, pointer, issues);
    assertion(step, pointer, issues);
    retry(step, pointer, issues);
}

fn skip(step: &Object, index: usize, count: usize, pointer: &str, issues: &mut Issues) {
    let p = child(pointer, "skip_condition");
    let Some(value) = step.get("skip_condition").filter(|v| !v.is_null()) else {
        return;
    };
    let Some(rule) = value.as_object() else {
        issue(
            issues,
            "invalid_skip_condition",
            "Skip condition must be an object",
            p,
        );
        return;
    };
    if rule.get("enabled").is_some_and(|v| !v.is_boolean()) {
        issue(
            issues,
            "invalid_skip_enabled",
            "Skip enabled must be boolean",
            child(&p, "enabled"),
        );
        return;
    }
    if value["enabled"].as_bool() != Some(true) {
        return;
    }
    if text(step, "action") == Some("start") {
        issue(
            issues,
            "start_step_cannot_skip",
            "Start step cannot be skipped",
            &p,
        );
    }
    if let Some(target) = rule.get("skip_to_step_index").filter(|v| !v.is_null()) {
        if !target
            .as_u64()
            .is_some_and(|n| ((index as u64 + 2)..=count as u64).contains(&n))
        {
            issue(
                issues,
                "invalid_skip_target",
                "Skip target must be a later existing step using a 1-based index",
                child(&p, "skip_to_step_index"),
            );
        }
    }
    match mode(rule, "mode", "numeric") {
        Some("numeric") => {
            if !matches!(text(rule, "operator"), Some("gt" | "lt")) {
                issue(
                    issues,
                    "invalid_skip_operator",
                    "Numeric skip operator is invalid",
                    child(&p, "operator"),
                );
            }
            number(rule, "value", &p, issues, f64::MIN, f64::MAX, true);
            rect(rule, "region", &p, issues);
        }
        Some("image") => {
            if !rule.contains_key("preview_base64") {
                issue(
                    issues,
                    "skip_template_missing",
                    "Image skip must contain a template",
                    child(&p, "preview_base64"),
                );
            }
            rect(rule, "preview_rect", &p, issues);
            number(rule, "threshold", &p, issues, 0.000001, 1.0, false);
        }
        Some("recognition_failure" | "execution_failure") => {}
        _ => issue(
            issues,
            "invalid_skip_mode",
            "Skip mode is not supported",
            child(&p, "mode"),
        ),
    }
}

fn assertion(step: &Object, pointer: &str, issues: &mut Issues) {
    let Some(value) = step.get("post_assertion").filter(|v| !v.is_null()) else {
        return;
    };
    let p = child(pointer, "post_assertion");
    let Some(rule) = value.as_object() else {
        issue(
            issues,
            "invalid_post_assertion",
            "Post assertion must be an object",
            p,
        );
        return;
    };
    if rule.get("enabled").is_some_and(|v| !v.is_boolean()) {
        issue(
            issues,
            "invalid_assertion_enabled",
            "Assertion enabled must be boolean",
            child(&p, "enabled"),
        );
        return;
    }
    if value["enabled"].as_bool() != Some(true) {
        return;
    }
    match mode(rule, "recognition_mode", "image") {
        Some("text") => {
            string(rule, "text", &p, issues, 200, true);
            rect(rule, "search_region", &p, issues);
        }
        Some("image") => {
            if !rule.contains_key("template_base64") {
                issue(
                    issues,
                    "assertion_template_missing",
                    "Assertion must contain a template",
                    child(&p, "template_base64"),
                );
            }
            rect(rule, "template_rect", &p, issues);
            number(rule, "threshold", &p, issues, 0.000001, 1.0, true);
        }
        _ => issue(
            issues,
            "invalid_assertion_mode",
            "Assertion mode must be image or text",
            child(&p, "recognition_mode"),
        ),
    }
    number(rule, "timeout_seconds", &p, issues, 0.1, 300.0, true);
    number(rule, "poll_interval_seconds", &p, issues, 0.05, 10.0, true);
    integer(rule, "max_retries", &p, issues, 1, 20, true);
}

fn retry(step: &Object, pointer: &str, issues: &mut Issues) {
    let Some(value) = step.get("failure_retry").filter(|v| !v.is_null()) else {
        return;
    };
    let p = child(pointer, "failure_retry");
    let Some(rule) = value.as_object() else {
        issue(
            issues,
            "invalid_failure_retry",
            "Failure retry must be an object",
            p,
        );
        return;
    };
    if rule.get("enabled").is_some_and(|v| !v.is_boolean()) {
        issue(
            issues,
            "invalid_failure_retry_enabled",
            "Failure retry enabled must be boolean",
            child(&p, "enabled"),
        );
        return;
    }
    if value["enabled"].as_bool() != Some(true) {
        return;
    }
    if text(step, "action") == Some("start") {
        issue(
            issues,
            "start_step_cannot_retry",
            "Start step cannot use failure retry",
            &p,
        );
    }
    if text(rule, "process_script_id")
        .and_then(|v| v.parse::<Uuid>().ok())
        .is_none()
    {
        issue(
            issues,
            "invalid_retry_process_script",
            "Failure retry must reference a process script ID",
            child(&p, "process_script_id"),
        );
    }
    integer(rule, "max_retries", &p, issues, 1, 20, true);
}

pub(super) fn popups(value: &Value, count: usize, issues: &mut Issues) {
    if value.is_null() {
        return;
    }
    let Some(rules) = value.as_array().filter(|v| v.len() <= 50) else {
        issue(
            issues,
            "invalid_independent_rules",
            "Independent rules must be an array of at most 50 items",
            "/global_popups",
        );
        return;
    };
    for (index, value) in rules.iter().enumerate() {
        let p = format!("/global_popups/{index}");
        let Some(rule) = value.as_object() else {
            issue(
                issues,
                "invalid_independent_rule",
                "Independent rule must be an object",
                p,
            );
            continue;
        };
        string(rule, "name", &p, issues, 200, false);
        bool_field(rule, "enabled", &p, issues);
        click(rule, &p, issues);
        if matches!(
            text(rule, "click_mode"),
            Some("match_offset" | "color_marker")
        ) || rule.get("image_branches").is_some_and(truthy)
        {
            issue(
                issues,
                "invalid_independent_rule_click",
                "Independent rules do not support offset, color or image branches",
                &p,
            );
        }
        match mode(rule, "recognition_mode", "image") {
            Some("text") if !nonempty(rule.get("text"), 200) => issue(
                issues,
                "invalid_independent_rule_text",
                "Independent rule OCR text must contain 1 to 200 characters",
                child(&p, "text"),
            ),
            Some("image") if !rule.contains_key("template_base64") => issue(
                issues,
                "independent_rule_template_missing",
                "Independent rule must contain a template",
                child(&p, "template_base64"),
            ),
            Some("text" | "image") => {}
            _ => issue(
                issues,
                "invalid_independent_rule_recognition",
                "Independent rule recognition must be image or text",
                child(&p, "recognition_mode"),
            ),
        }
        rect(rule, "template_rect", &p, issues);
        rect(rule, "click_template_rect", &p, issues);
        point(rule, "click", &p, issues);
        number(rule, "threshold", &p, issues, 0.000001, 1.0, false);
        number(rule, "click_threshold", &p, issues, 0.000001, 1.0, false);
        number(rule, "cooldown_seconds", &p, issues, 0.0, 300.0, false);
        number(rule, "timeout_seconds", &p, issues, 0.1, MAX_RUNTIME, false);
        number(
            rule,
            "wait_after_click_seconds",
            &p,
            issues,
            0.0,
            300.0,
            false,
        );
        integer(rule, "click_count", &p, issues, 1, 10, false);
        integer(rule, "click_interval_ms", &p, issues, 0, 60_000, false);
        let indexes = rule.get("step_indexes").filter(|v| !v.is_null());
        let from = rule.get("from_step_index");
        let through = rule.get("through_step_index");
        if from.is_some() || through.is_some() {
            let start = from.map_or(Some(1), Value::as_u64);
            let end = through.map_or(Some(count as u64), Value::as_u64);
            if indexes.is_some()
                || !matches!((start,end),(Some(a),Some(b)) if 1<=a && a<=b && b<=count as u64)
            {
                issue(
                    issues,
                    "invalid_independent_rule_scope",
                    "Independent rule range is invalid or mixed with a list",
                    &p,
                );
            }
        }
        if let Some(values) = indexes {
            if !values.as_array().is_some_and(|xs| {
                !xs.is_empty()
                    && xs
                        .iter()
                        .all(|v| v.as_u64().is_some_and(|i| (1..=count as u64).contains(&i)))
            }) {
                issue(
                    issues,
                    "invalid_independent_rule_scope",
                    "Independent rule step indexes are invalid",
                    child(&p, "step_indexes"),
                );
            }
        }
    }
}
