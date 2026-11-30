use serde_json::{Value, json};
use sqlx::PgPool;

use super::Event;
use crate::notification::enqueue::{self, Source};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/outbox_notification.rs"]
mod outbox_notification_contract;

pub(super) async fn materialize(pool: &PgPool, event: &Event) -> Result<(), &'static str> {
    let Some((kind, payload)) = project(event) else {
        return Ok(());
    };
    enqueue::materialize(
        pool,
        Source {
            event: event.id,
            kind,
            source_type: &event.aggregate_type,
            id: event.aggregate_id,
            correlation: event.correlation,
            occurred_at: event.occurred_at,
            payload,
        },
    )
    .await
    .map(|_| ())
    .map_err(|_| "NotificationDomainError")
}

fn text(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None => fallback.to_owned(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Null) => "None".to_owned(),
        Some(Value::Bool(value)) => if *value { "True" } else { "False" }.to_owned(),
        Some(value) => al1s_maa::canonical_json(value),
    }
}

fn condition(payload: &Value) -> String {
    let rendered = match payload["mode"].as_str() {
        Some("recognition_failure") => "识别失败，已按配置跳过",
        Some("execution_failure") => "执行失败，已按配置跳过",
        Some("image") => {
            return format!(
                "图片命中，匹配阈值{}",
                text(payload.get("threshold"), "未记录")
            );
        }
        Some("numeric") => {
            let operator = match payload["operator"].as_str() {
                Some("gt") => "大于",
                Some("lt") => "小于",
                _ => "比较",
            };
            return format!("识别数值{operator}{}", text(payload.get("value"), "未记录"));
        }
        _ => "条件已命中（旧报告未记录条件参数）",
    };
    rendered.to_owned()
}

fn project(event: &Event) -> Option<(&'static str, Value)> {
    if event.version != 1 {
        return None;
    }
    let payload = &event.payload;
    let id = event.aggregate_id;
    let (kind, summary, copy) = match (event.aggregate_type.as_str(), event.kind.as_str()) {
        ("maa_import_batch", "maa.archive-import.failed.v1")
            if payload["error_code"].as_str() != Some("archive_import_cancelled") =>
        {
            (
                "operation_failure",
                format!("脚本归档导入失败或超时；批次：{id}；具体原因请查看批次详情"),
                &[][..],
            )
        }
        ("terminal", "terminal.storage_low.v1") => (
            "storage_low",
            format!(
                "终端临时文件磁盘可用空间低于20%；终端：{id}；可用：{}字节；总容量：{}字节",
                text(payload.get("available_bytes"), "None"),
                text(payload.get("total_bytes"), "None")
            ),
            &[][..],
        ),
        ("terminal", "terminal.offline.v1") => (
            "terminal_alert",
            format!("终端心跳超时，已标记离线；终端：{id}"),
            &[][..],
        ),
        ("terminal", "terminal.maintenance_failed.v1") => (
            "terminal_alert",
            format!(
                "终端维护失败或结果未确认；终端：{id}；原因：{}",
                text(payload.get("reason"), "unknown")
            ),
            &[][..],
        ),
        ("execution", "execution.conditional_skip.v1") => {
            let module = text(payload.get("module_number"), "?");
            let step = text(
                payload
                    .get("module_step_number")
                    .or_else(|| payload.get("step_number")),
                "?",
            );
            let condition = condition(payload);
            let target = text(payload.get("target_step_number"), "下一步");
            (
                "conditional_skip",
                format!(
                    "条件跳过；组合第{module}步，脚本第{step}步；执行记录：{id}；条件：{condition}；跳转：{target}"
                ),
                &["task_id", "terminal_id", "attempt_id", "capture_id"][..],
            )
        }
        ("execution", "execution.ended.v1" | "execution.retry_queued.v1")
            if payload["result_kind"].as_str() == Some("failure") =>
        {
            (
                "script_failure",
                format!("脚本执行失败；执行记录：{id}"),
                &["task_id", "attempt_id"][..],
            )
        }
        _ => return None,
    };
    let mut intent = json!({"summary":summary});
    if event.aggregate_type == "execution" {
        intent["execution_id"] = json!(id);
    }
    for key in copy {
        if let Some(value) = payload.get(*key) {
            intent[key] = value.clone();
        }
    }
    Some((kind, intent))
}
