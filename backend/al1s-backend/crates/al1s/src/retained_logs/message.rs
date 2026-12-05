use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::Level;

static SECRET_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(token|secret|password|passwd|authorization|cookie|api[_-]?key|private[_-]?key)",
    )
    .expect("valid secret-key regex")
});
static SECRET_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(["']?(?:access[_-]?token|refresh[_-]?token|token|secret|password|passwd|"#,
        r#"authorization|cookie|api[_-]?key|private[_-]?key)["']?\s*[:=]\s*)"#,
        r#"(?:"(?:[^"\\]|\\.)*"|'[^']*'|[^\s,;&}]+)"#
    ))
    .expect("valid secret-value regex")
});
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bBearer\s+[^\s,;"']+"#).expect("valid bearer regex"));
static URL_CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(https?://)[^\s/@:]+:[^\s/@]+@").expect("valid URL credential regex")
});
static URL_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(https?://[^\s?#]+)\?[^\s"']+"#).expect("valid URL query regex")
});
static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("valid ANSI regex"));
static NETWORK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)connect|disconnect|reconnect|network|timeout|offline|online|",
        r"(?:web)?socket[\s_-]+(?:open|clos|fail|error|broken|reset)|连接|断开|网络|超时|登录|离线|上线"
    ))
    .expect("valid network keyword regex")
});
static ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(error|exception|fatal|critical|failed|failure)\b|错误|失败|异常")
        .expect("valid error keyword regex")
});
static WARNING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(warn|warning)\b|警告").expect("valid warning keyword regex")
});
static HTTP_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""\s+([45]\d\d)\s+"#).expect("valid HTTP status regex"));
static TEXT_LEVEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^(?:\[[0-9:. +\-TZ]+\]\s*)?(?:\[(debug|info|warn|warning|error|fatal|critical|d|i|w|e)\]|",
        r"(debug|info|warning|error|critical):)(?:\s|$)"
    ))
    .expect("valid text-level regex")
});
static RUST_LEVEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\[\d{4}-\d{2}-\d{2}T[0-9:.+\-Z]+\s+(trace|debug|info|warn|error)\s+[^\]]+\]")
        .expect("valid Rust log-level regex")
});
static NODE_WARNING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\(node:\d+\)\s+[A-Za-z]*Warning:").expect("valid Node warning regex")
});
static NGINX_LEVEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^\d{4}/\d{2}/\d{2} \d{2}:\d{2}:\d{2} ",
        r"\[(debug|info|notice|warn|error|crit|alert|emerg)\] \d+#\d+:"
    ))
    .expect("valid nginx-level regex")
});

fn clean_text(text: &str) -> String {
    let plain: String = ANSI
        .replace_all(text, "")
        .chars()
        .map(|c| {
            if matches!(c, '\n' | '\t') || c >= ' ' {
                c
            } else {
                '�'
            }
        })
        .collect();
    let text = URL_CREDENTIAL.replace_all(&plain, "${1}[已隐藏]@");
    let text = URL_QUERY.replace_all(&text, "${1}?[已隐藏]");
    let text = BEARER.replace_all(&text, "Bearer [已隐藏]");
    SECRET_VALUE.replace_all(&text, "${1}[已隐藏]").into_owned()
}

fn clean_value(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, field) in fields {
                if SECRET_KEY.is_match(key) {
                    *field = "[已隐藏]".into();
                } else {
                    clean_value(field);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(clean_value),
        Value::String(text) => *text = clean_text(text),
        _ => {}
    }
}

pub(super) fn describe(body: &str, priority: u16) -> (Level, String, bool) {
    let mut parsed: Option<Value> = if body.trim_start().starts_with(['{', '[']) {
        serde_json::from_str(body).ok()
    } else {
        None
    };
    let object = parsed.as_ref().and_then(Value::as_object);
    let mut level = object
        .and_then(|o| o.get("level"))
        .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_lowercase))
        .unwrap_or_default();
    if level.is_empty() {
        let stripped = ANSI.replace_all(body, "");
        if let Some(c) = NGINX_LEVEL.captures(stripped.trim()) {
            level = c[1].into();
        } else if let Some(c) = RUST_LEVEL.captures(stripped.trim()) {
            level = c[1].to_lowercase();
        } else if let Some(c) = TEXT_LEVEL.captures(stripped.trim()) {
            level = c
                .get(1)
                .or_else(|| c.get(2))
                .expect("matched level")
                .as_str()
                .to_lowercase();
        } else if NODE_WARNING.is_match(stripped.trim()) {
            level = "warning".into();
        } else if matches!(
            body.trim(),
            "[PMHQ-INIT] Step 0: Checking main process" | "[PMHQ-INIT] Step 1: Initializing logger"
        ) || body
            .trim()
            .strip_prefix("[PMHQ-INIT] Step 0: Not main process (PID ")
            .and_then(|rest| rest.split_once("), skipping. cmdline: "))
            .is_some_and(|(pid, _)| {
                !pid.is_empty() && pid.bytes().all(|digit| digit.is_ascii_digit())
            })
        {
            level = "info".into();
        }
    }
    let http = if let Some(o) = object {
        o.get("status_code")
            .or_else(|| o.get("status"))
            .and_then(Value::as_i64)
            .filter(|n| (400..=599).contains(n))
    } else {
        HTTP_ERROR.captures(body).and_then(|c| c[1].parse().ok())
    };
    let worker_failed = object.is_some_and(|o| {
        o.get("event").and_then(Value::as_str) == Some("platform_worker_cycle")
            && o.get("failed")
                .and_then(Value::as_i64)
                .is_some_and(|n| n > 0)
    });
    let category = if http.is_some_and(|code| code >= 500)
        || worker_failed
        || matches!(
            level.as_str(),
            "error" | "critical" | "fatal" | "exception" | "e" | "crit" | "alert" | "emerg"
        ) {
        Level::Error
    } else if http.is_some() || matches!(level.as_str(), "warn" | "warning" | "w") {
        Level::Warning
    } else if matches!(
        level.as_str(),
        "debug" | "info" | "notice" | "trace" | "d" | "i"
    ) {
        Level::Info
    } else if ERROR.is_match(body) || (!WARNING.is_match(body) && priority % 8 <= 3) {
        Level::Error
    } else if WARNING.is_match(body) || priority % 8 == 4 {
        Level::Warning
    } else {
        Level::Info
    };
    let text = match parsed.as_mut() {
        Some(value) => {
            clean_value(value);
            value.to_string()
        }
        None => clean_text(body),
    };
    let mut chars = text.trim().chars();
    let mut message: String = chars.by_ref().take(500).collect();
    if chars.next().is_some() {
        message.push('…');
    }
    (
        category,
        message,
        category != Level::Info || NETWORK.is_match(body),
    )
}
