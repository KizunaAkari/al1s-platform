use serde_json::Value;

use crate::compiler::{RECOGNITION, SYSTEM_KEY};

use super::{
    Issues, MAX_RUNTIME, Object, bool_field, child, integer, issue, mode, number, point, rect,
    string, truthy,
};

const COMMON: &[&str] = &[
    "action",
    "failure_retry",
    "post_assertion",
    "skip_condition",
    "timeout_seconds",
    "region_previews",
];

fn action_fields(action: &str) -> Option<&'static [&'static str]> {
    Some(match action {
        "wait_text" => &["text", "search_region", "poll_interval_seconds"],
        "click_text" => &["text", "search_region", "poll_interval_seconds"],
        "tap" => &["x", "y"],
        "swipe" => &["x1", "y1", "x2", "y2", "duration_ms"],
        "start" => &[],
        "cleanup" => &[],
        "back" => &[],
        "home" => &[],
        "task_view" => &[],
        "feedback" => &["message", "subject"],
        "screenshot" => &[],
        "wait" => &["seconds"],
        "wait_random" => &["min_seconds", "max_seconds"],
        "recognize_execute" => &[
            "recognition_mode",
            "execution_mode",
            "template_base64",
            "template_rect",
            "threshold",
            "text",
            "search_region",
            "poll_interval_seconds",
            "click",
            "swipe",
            "click_template_base64",
            "click_template_rect",
            "click_threshold",
            "execution_count",
            "execution_interval_ms",
        ],
        "launch_app" => &[
            "activity",
            "force_stop_before_launch",
            "package",
            "wait_seconds",
        ],
        "wait_image" => &[
            "consecutive_match_count",
            "poll_interval_seconds",
            "template_base64",
            "template_rect",
            "threshold",
            "timeout_seconds",
        ],
        "smart_swipe" => &[
            "mode",
            "poll_interval_seconds",
            "swipe",
            "swipe_duration_ms",
            "swipe_for_seconds",
            "template_base64",
            "template_rect",
            "threshold",
            "timeout_seconds",
            "wait_after_swipe_seconds",
        ],
        "course_schedule" => &[
            "course_action_timeout_seconds",
            "course_region_count",
            "course_target_avatars",
            "course_ticket_limit",
        ],
        "wait_click" => &[
            "click",
            "click_count",
            "click_interval_ms",
            "click_mode",
            "click_template_base64",
            "click_template_rect",
            "click_threshold",
            "image_branches",
            "marker_absence_checks",
            "marker_component_max_area",
            "marker_component_min_area",
            "marker_group_distance",
            "marker_hsv_lower",
            "marker_hsv_upper",
            "match_anchor",
            "match_index",
            "match_max_clicks",
            "match_offset_x",
            "match_offset_y",
            "match_order",
            "poll_interval_seconds",
            "search_region",
            "template_base64",
            "template_rect",
            "threshold",
            "timeout_seconds",
            "wait_after_click_seconds",
        ],
        _ => return None,
    })
}

pub(super) fn validate(step: &Object, action: Option<&str>, pointer: &str, issues: &mut Issues) {
    let Some((action, allowed)) = action.and_then(|a| action_fields(a).map(|allowed| (a, allowed)))
    else {
        issue(
            issues,
            "unregistered_action",
            "Step action is not registered",
            child(pointer, "action"),
        );
        return;
    };
    let system = SYSTEM_KEY.contains(&action);
    let waits_after = system || RECOGNITION.contains(&action);
    if system {
        number(
            step,
            "wait_before_execution_seconds",
            pointer,
            issues,
            0.0,
            MAX_RUNTIME,
            false,
        );
    }
    if waits_after {
        number(
            step,
            "wait_after_execution_seconds",
            pointer,
            issues,
            0.0,
            MAX_RUNTIME,
            false,
        );
    }
    let mut unknown: Vec<_> = step
        .keys()
        .filter(|key| {
            let k = key.as_str();
            !(COMMON.contains(&k)
                || allowed.contains(&k)
                || (waits_after && k == "wait_after_execution_seconds")
                || (system && k == "wait_before_execution_seconds"))
        })
        .collect();
    unknown.sort_unstable();
    for key in unknown {
        issue(
            issues,
            "unknown_action_field",
            "Action parameter is not supported",
            child(pointer, key),
        );
    }
    match action {
        "tap" | "swipe" => {
            let fields: &[&str] = if action == "tap" {
                &["x", "y"]
            } else {
                &["x1", "y1", "x2", "y2"]
            };
            for key in fields {
                integer(step, key, pointer, issues, 0, 8191, true);
            }
            if action == "swipe" {
                integer(step, "duration_ms", pointer, issues, 1, 60_000, true);
            }
        }
        "wait_text" | "click_text" => {
            string(step, "text", pointer, issues, 200, true);
            rect(step, "search_region", pointer, issues);
            number(
                step,
                "poll_interval_seconds",
                pointer,
                issues,
                0.05,
                10.0,
                false,
            );
        }
        "wait" => number(step, "seconds", pointer, issues, 0.0, MAX_RUNTIME, true),
        "wait_random" => {
            number(step, "min_seconds", pointer, issues, 0.0, MAX_RUNTIME, true);
            number(step, "max_seconds", pointer, issues, 0.0, MAX_RUNTIME, true);
            let lower = step.get("min_seconds").and_then(Value::as_f64);
            let upper = step.get("max_seconds").and_then(Value::as_f64);
            let timeout = step
                .get("timeout_seconds")
                .map_or(Some(MAX_RUNTIME), Value::as_f64);
            if matches!((lower,upper),(Some(a),Some(b)) if a>b) {
                issue(
                    issues,
                    "invalid_wait_range",
                    "Wait range is reversed",
                    pointer,
                );
            }
            if matches!((upper,timeout),(Some(a),Some(b)) if a>b) {
                issue(
                    issues,
                    "wait_exceeds_timeout",
                    "Wait exceeds step timeout",
                    pointer,
                );
            }
        }
        "recognize_execute" => recognize(step, pointer, issues),
        "launch_app" => {
            string(step, "package", pointer, issues, 255, true);
            string(step, "activity", pointer, issues, 255, false);
            bool_field(step, "force_stop_before_launch", pointer, issues);
            number(step, "wait_seconds", pointer, issues, 0.0, 300.0, false);
        }
        "wait_image" | "smart_swipe" | "wait_click" => {
            recognition_parameters(step, pointer, issues)
        }
        _ => {}
    }
    match action {
        "wait_image" => integer(
            step,
            "consecutive_match_count",
            pointer,
            issues,
            1,
            i64::MAX,
            false,
        ),
        "smart_swipe" => swipe(step, pointer, issues),
        "wait_click" => click(step, pointer, issues),
        "course_schedule" => course_schedule(step, pointer, issues),
        "feedback" => {
            string(step, "subject", pointer, issues, 200, false);
            string(step, "message", pointer, issues, 2_000, false);
        }
        _ => {}
    }
}

fn recognition_parameters(obj: &Object, pointer: &str, issues: &mut Issues) {
    if !obj.contains_key("template_base64") {
        issue(
            issues,
            "recognition_template_missing",
            "Recognition action must contain a template",
            child(pointer, "template_base64"),
        );
    }
    rect(obj, "template_rect", pointer, issues);
    number(obj, "threshold", pointer, issues, 0.000001, 1.0, false);
    number(
        obj,
        "timeout_seconds",
        pointer,
        issues,
        0.1,
        MAX_RUNTIME,
        false,
    );
    number(
        obj,
        "poll_interval_seconds",
        pointer,
        issues,
        0.05,
        10.0,
        false,
    );
}

pub(super) fn click(step: &Object, pointer: &str, issues: &mut Issues) {
    let click_mode = mode(step, "click_mode", "fixed");
    if !matches!(
        click_mode,
        Some(
            "color_marker"
                | "fixed"
                | "image"
                | "match_center"
                | "match_offset"
                | "template_center"
        )
    ) {
        issue(
            issues,
            "invalid_click_mode",
            "Click mode is not supported",
            child(pointer, "click_mode"),
        );
    }
    fixed_coordinates(step, pointer, issues, click_mode == Some("fixed"));
    if click_mode == Some("image") {
        require_click_template(step, pointer, issues);
    }
    if click_mode == Some("match_offset")
        && !step.get("template_rect").is_some_and(Value::is_object)
    {
        issue(
            issues,
            "click_template_rect_missing",
            "Offset click requires the template rectangle",
            child(pointer, "template_rect"),
        );
    }
    if matches!(click_mode, Some("match_offset" | "color_marker"))
        && step.get("image_branches").is_some_and(truthy)
    {
        issue(
            issues,
            "incompatible_image_branches",
            "This click mode does not support image branches",
            child(pointer, "image_branches"),
        );
    }
    rect(step, "click_template_rect", pointer, issues);
    rect(step, "search_region", pointer, issues);
    number(
        step,
        "click_threshold",
        pointer,
        issues,
        0.000001,
        1.0,
        false,
    );
    number(
        step,
        "wait_after_click_seconds",
        pointer,
        issues,
        0.0,
        300.0,
        false,
    );
    integer(step, "click_count", pointer, issues, 1, i64::MAX, false);
    integer(
        step,
        "click_interval_ms",
        pointer,
        issues,
        0,
        3_600_000,
        false,
    );
    integer(step, "match_index", pointer, issues, 1, 10_000, false);
    integer(step, "match_max_clicks", pointer, issues, 1, 10_000, false);
    number(
        step,
        "match_offset_x",
        pointer,
        issues,
        -100_000.0,
        100_000.0,
        false,
    );
    number(
        step,
        "match_offset_y",
        pointer,
        issues,
        -100_000.0,
        100_000.0,
        false,
    );
    branches(step.get("image_branches"), pointer, issues);
}

fn recognize(step: &Object, pointer: &str, issues: &mut Issues) {
    let recognition = step.get("recognition_mode").and_then(Value::as_str);
    match recognition {
        Some("image") => recognition_parameters(step, pointer, issues),
        Some("text") => {
            string(step, "text", pointer, issues, 200, true);
            rect(step, "search_region", pointer, issues);
            number(
                step,
                "poll_interval_seconds",
                pointer,
                issues,
                0.05,
                10.0,
                false,
            );
        }
        _ => issue(
            issues,
            "invalid_recognition_mode",
            "Recognition mode is not supported",
            child(pointer, "recognition_mode"),
        ),
    }
    match step.get("execution_mode").and_then(Value::as_str) {
        Some("fixed_tap") => fixed_coordinates(step, pointer, issues, true),
        Some("fixed_swipe") => swipe(step, pointer, issues),
        Some("match_center") if recognition != Some("image") => issue(
            issues,
            "match_center_requires_image",
            "Image-center reuse requires image recognition",
            child(pointer, "execution_mode"),
        ),
        Some("match_center") => {}
        Some("image_center") => {
            require_click_template(step, pointer, issues);
            rect(step, "click_template_rect", pointer, issues);
            number(
                step,
                "click_threshold",
                pointer,
                issues,
                0.000001,
                1.0,
                false,
            );
        }
        _ => issue(
            issues,
            "invalid_execution_mode",
            "Execution mode is not supported",
            child(pointer, "execution_mode"),
        ),
    }
    integer(step, "execution_count", pointer, issues, 1, i64::MAX, false);
    integer(
        step,
        "execution_interval_ms",
        pointer,
        issues,
        0,
        3_600_000,
        false,
    );
}

fn require_click_template(obj: &Object, pointer: &str, issues: &mut Issues) {
    if !obj.contains_key("click_template_base64") {
        issue(
            issues,
            "click_template_missing",
            "Image click requires a template",
            child(pointer, "click_template_base64"),
        );
    }
}

fn fixed_coordinates(obj: &Object, pointer: &str, issues: &mut Issues, required: bool) {
    point(obj, "click", pointer, issues);
    if required && !obj.get("click").is_some_and(Value::is_object) {
        issue(
            issues,
            "click_point_missing",
            "Fixed click requires coordinates",
            child(pointer, "click"),
        );
    }
}

fn swipe(obj: &Object, pointer: &str, issues: &mut Issues) {
    if !matches!(
        mode(obj, "mode", "until_image"),
        Some("after_image" | "until_image")
    ) {
        issue(
            issues,
            "invalid_swipe_mode",
            "Swipe mode is not supported",
            child(pointer, "mode"),
        );
    }
    let p = child(pointer, "swipe");
    if let Some(swipe) = obj.get("swipe").and_then(Value::as_object) {
        for k in ["x1", "y1", "x2", "y2"] {
            number(swipe, k, &p, issues, 0.0, 100_000.0, true);
        }
        number(swipe, "duration_ms", &p, issues, 1.0, 60_000.0, true);
    } else {
        issue(
            issues,
            "invalid_swipe",
            "Swipe coordinates must be an object",
            p,
        );
    }
    integer(obj, "swipe_duration_ms", pointer, issues, 1, 60_000, false);
    number(
        obj,
        "swipe_for_seconds",
        pointer,
        issues,
        0.1,
        MAX_RUNTIME,
        false,
    );
    number(
        obj,
        "wait_after_swipe_seconds",
        pointer,
        issues,
        0.0,
        300.0,
        false,
    );
}

fn course_schedule(step: &Object, pointer: &str, issues: &mut Issues) {
    integer(step, "course_region_count", pointer, issues, 1, 100, true);
    integer(step, "course_ticket_limit", pointer, issues, 1, 1_000, true);
    number(
        step,
        "course_action_timeout_seconds",
        pointer,
        issues,
        0.1,
        MAX_RUNTIME,
        true,
    );
    let p = child(pointer, "course_target_avatars");
    let Some(items) = step
        .get("course_target_avatars")
        .and_then(Value::as_array)
        .filter(|a| (1..=100).contains(&a.len()))
    else {
        issue(
            issues,
            "invalid_course_targets",
            "Course schedule must contain 1 to 100 target avatars",
            p,
        );
        return;
    };
    for (index, avatar) in items.iter().enumerate() {
        let p = format!("{p}/{index}");
        let Some(avatar) = avatar.as_object() else {
            issue(
                issues,
                "invalid_course_target",
                "Course target must be an object",
                p,
            );
            continue;
        };
        string(avatar, "name", &p, issues, 200, true);
        if !avatar.contains_key("template_base64") {
            issue(
                issues,
                "course_target_template_missing",
                "Course target must contain a template",
                child(&p, "template_base64"),
            );
        }
        rect(avatar, "template_rect", &p, issues);
        number(avatar, "threshold", &p, issues, 0.000001, 1.0, false);
        integer(avatar, "screen_width", &p, issues, 1, 100_000, false);
        integer(avatar, "screen_height", &p, issues, 1, 100_000, false);
    }
}

fn branches(value: Option<&Value>, pointer: &str, issues: &mut Issues) {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return;
    };
    let p = child(pointer, "image_branches");
    let Some(items) = value.as_array().filter(|a| a.len() <= 20) else {
        issue(
            issues,
            "invalid_image_branches",
            "Image branches must be an array of at most 20 items",
            p,
        );
        return;
    };
    for (index, item) in items.iter().enumerate() {
        let p = format!("{p}/{index}");
        let Some(branch) = item.as_object() else {
            issue(
                issues,
                "invalid_image_branch",
                "Image branch must be an object",
                p,
            );
            continue;
        };
        string(branch, "id", &p, issues, 100, false);
        string(branch, "name", &p, issues, 200, false);
        if !branch.contains_key("template_base64") {
            issue(
                issues,
                "branch_template_missing",
                "Image branch must contain a template",
                child(&p, "template_base64"),
            );
        }
        rect(branch, "template_rect", &p, issues);
        number(branch, "threshold", &p, issues, 0.000001, 1.0, true);
        let click_mode = mode(branch, "click_mode", "match_center");
        if !matches!(click_mode, Some("image" | "match_center")) {
            issue(
                issues,
                "invalid_branch_click_mode",
                "Image branch click mode is invalid",
                child(&p, "click_mode"),
            );
        }
        if click_mode == Some("image") && !branch.contains_key("click_template_base64") {
            issue(
                issues,
                "branch_click_template_missing",
                "Image click branch must contain a click template",
                child(&p, "click_template_base64"),
            );
        }
        rect(branch, "click_template_rect", &p, issues);
        number(branch, "click_threshold", &p, issues, 0.000001, 1.0, false);
        integer(branch, "click_count", &p, issues, 1, i64::MAX, false);
        integer(branch, "click_interval_ms", &p, issues, 0, 3_600_000, false);
        number(
            branch,
            "timeout_seconds",
            &p,
            issues,
            0.1,
            MAX_RUNTIME,
            false,
        );
        number(
            branch,
            "click_timeout_seconds",
            &p,
            issues,
            0.1,
            MAX_RUNTIME,
            false,
        );
        number(
            branch,
            "wait_after_click_seconds",
            &p,
            issues,
            0.0,
            300.0,
            false,
        );
        rect(branch, "search_region", &p, issues);
        rect(branch, "click_search_region", &p, issues);
    }
}
