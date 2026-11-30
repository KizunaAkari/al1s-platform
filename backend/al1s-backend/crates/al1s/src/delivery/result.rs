use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use super::{Error, lock_report, one, receipt, record_event, report_hash, terminal_transition};
use crate::lineup::{Catalog, records};
use crate::package::{FrozenExecution, persist_queued};
use crate::scheduler::settle_task;

const MISSING: Error = Error::Missing("execution_attempt_not_found", "Execution Attempt not found");
const INCOMPLETE: Error = Error::Conflict(
    "terminal_report_state_incomplete",
    "Report state is incomplete",
);
const CHANGED: Error = Error::Conflict("attempt_result_conflict", "Execution changed concurrently");

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Success,
    Failure,
    Cancelled,
    TimedOut,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct ResultInput {
    #[serde(default = "one")]
    pub protocol_version: u32,
    report_id: Uuid,
    package_id: Uuid,
    lease_id: Uuid,
    pub lease_version: i32,
    result: Kind,
    pub error_code: Option<String>,
    #[serde(default)]
    retryable: bool,
    occurred_at: DateTime<Utc>,
    diagnostic: Option<Map<String, Value>>,
}

pub(crate) async fn receive_result(
    pool: &PgPool,
    catalog: &Catalog,
    terminal: Uuid,
    attempt: Uuid,
    input: ResultInput,
    correlation: Uuid,
) -> Result<Value, Error> {
    let report = input.report_id;
    let package = input.package_id;
    let now = Utc::now();
    let mut payload = json!({"attempt_id":attempt,"package_id":package,"lease_id":input.lease_id,
        "lease_version":input.lease_version,"result_kind":input.result.name(),
        "error_code":input.error_code,"retryable":input.retryable});
    if let Some(diag) = input.diagnostic.clone() {
        let diag = Value::Object(diag);
        if diagnostic_size(&diag) > 1_048_576 {
            return Err(Error::Invalid(
                "execution_diagnostic_too_large",
                "Diagnostic exceeds 1 MiB",
            ));
        }
        payload["diagnostic"] = diag;
    }
    let digest = report_hash(&payload);
    let mut tx = pool.begin().await?;
    lock_report(&mut tx, terminal, report).await?;
    if let Some((original, stored, disposition)) = sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT attempt_id,payload_hash,disposition FROM terminal_reports WHERE terminal_id = $1 AND report_id = $2",
    ).bind(terminal).bind(report).fetch_optional(&mut *tx).await? {
        if stored != digest { return Err(receipt::REUSED_REPORT); }
        let (execution, attempt_status, execution_status) = sqlx::query_as::<_, (Uuid,String,String)>(
            "SELECT e.id,a.status,e.status FROM execution_attempts a JOIN executions e ON e.id = a.execution_id
             WHERE a.id = $1",
        ).bind(original).fetch_optional(&mut *tx).await?.ok_or(INCOMPLETE)?;
        let retry = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM execution_attempts WHERE execution_id = $1 AND id <> $2 AND status IN ('queued','running')",
        ).bind(execution).bind(original).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        return Ok(response(report,&disposition,&execution_status,&attempt_status,retry));
    }
    let ctx = receipt::context(&mut tx, terminal, package, attempt)
        .await
        .map_err(|error| match error {
            Error::Missing(..) | Error::Conflict("task_package_state_incomplete", _) => MISSING,
            other => other,
        })?;
    let lease = sqlx::query_scalar::<_, Uuid>(
        "SELECT l.id FROM execution_leases l JOIN execution_attempts a ON a.lease_id = l.id
         WHERE l.id = $1 AND l.row_version = $2 AND a.id = $3 AND l.owner_kind = 'execution_attempt'
           AND l.owner_id = a.id AND l.released_at IS NULL FOR UPDATE OF l",
    )
    .bind(input.lease_id)
    .bind(input.lease_version)
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await?;
    let current = lease.is_some() && ctx.execution_status == "running";
    let disposition = if current { "accepted" } else { "stale" };
    let mut execution_status = ctx.execution_status.clone();
    let mut attempt_status = ctx.attempt_status.clone();
    let mut retry = None;
    if current {
        let settled = settle(&mut tx, &ctx, (terminal, attempt), &input, correlation, now).await?;
        execution_status = settled.0.to_owned();
        attempt_status = settled.1.to_owned();
        retry = settled.2;
    }
    sqlx::query(
        "INSERT INTO terminal_reports (terminal_id,report_id,report_kind,disposition,attempt_id,package_id,
          lease_id,error_code,result_diagnostic,payload_hash,occurred_at,received_at)
         VALUES ($1,$2,'attempt_result',$3,$4,$5,$6,$7,$8,$9,$10,$11)",
    ).bind(terminal).bind(report).bind(disposition).bind(attempt).bind(package).bind(input.lease_id)
        .bind(&input.error_code).bind(current.then(|| payload.get("diagnostic")).flatten())
        .bind(digest).bind(input.occurred_at).bind(now).execute(&mut *tx).await?;
    if current {
        records::refresh_for_attempt(&mut tx, catalog, attempt).await?;
        for (aggregate, states) in [
            (
                ("execution_attempt", attempt),
                (ctx.attempt_status.as_str(), attempt_status.as_str()),
            ),
            (
                ("execution", ctx.execution),
                (ctx.execution_status.as_str(), execution_status.as_str()),
            ),
        ] {
            terminal_transition(&mut tx, aggregate, states, correlation, now).await?;
        }
        for mut metadata in conditional_skips(input.diagnostic.as_ref()) {
            metadata["attempt_id"] = json!(attempt);
            metadata["report_id"] = json!(report);
            metadata["task_id"] = json!(ctx.task);
            metadata["terminal_id"] = json!(terminal);
            record_event(
                &mut tx,
                ("execution.conditional_skip.v1", "execution", ctx.execution),
                correlation,
                now,
                "conditional_skip",
                metadata,
            )
            .await?;
        }
        let kind = input.result.name();
        let event = if retry.is_some() {
            "execution.retry_queued.v1".to_owned()
        } else {
            format!("execution.{execution_status}.v1")
        };
        record_event(&mut tx, (&event,"execution",ctx.execution), correlation, now, &format!("terminal_result_{kind}"),
            json!({"terminal_id":terminal,"attempt_id":attempt,"execution_id":ctx.execution,"result_kind":kind,
                  "task_id":ctx.task,"retry_attempt_id":retry})).await?;
    }
    tx.commit().await?;
    Ok(response(
        report,
        disposition,
        &execution_status,
        &attempt_status,
        retry,
    ))
}

async fn settle(
    tx: &mut Transaction<'_, Postgres>,
    ctx: &receipt::Context,
    ids: (Uuid, Uuid),
    input: &ResultInput,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(&'static str, &'static str, Option<Uuid>), Error> {
    if ctx.attempt_status != "running" {
        return Err(Error::Conflict(
            "invalid_execution_attempt_transition",
            "Attempt cannot be finalized",
        ));
    }
    let (terminal, attempt) = ids;
    let row = sqlx::query(
        "SELECT id,source_module,logical_content_id,revision_id,schema_version,manifest_hash,manifest,
            parameters,capability_requirements,terminal_id,target_device_id,timeout_seconds,max_retries,record_video
         FROM execution_snapshots WHERE execution_id = $1",
    ).bind(ctx.execution).fetch_optional(&mut **tx).await?
        .ok_or(Error::Conflict("execution_snapshot_missing","Execution snapshot is missing"))?;
    let max_retries = row.try_get::<i32, _>("max_retries")?;
    let schedule = sqlx::query_scalar::<_, String>(
        "SELECT status FROM task_schedules WHERE task_request_id = $1 FOR UPDATE",
    )
    .bind(ctx.task)
    .fetch_optional(&mut **tx)
    .await?;
    let attempt_no =
        sqlx::query_scalar::<_, i32>("SELECT attempt_no FROM execution_attempts WHERE id = $1")
            .bind(attempt)
            .fetch_one(&mut **tx)
            .await?;
    let kind = input.result;
    let (attempt_status, result, phase, retryable) = match kind {
        Kind::Success => ("ended", Some("success"), None, input.retryable),
        Kind::Failure => ("ended", Some("failure"), Some("runtime"), input.retryable),
        Kind::Cancelled => ("cancelled", None, None, false),
        Kind::TimedOut => ("timed_out", None, Some("cleanup"), false),
    };
    let retry = kind == Kind::Failure
        && input.retryable
        && attempt_no <= max_retries
        && schedule.as_deref().is_none_or(|status| status == "active");
    let changed = sqlx::query(
        "UPDATE execution_attempts SET status=$3, result=$4, ended_at=$5,error_code=$6,
          retryable=$7,failure_phase=$8,row_version=row_version+1 WHERE id=$1 AND row_version=$2 AND status = 'running'",
    ).bind(attempt).bind(ctx.attempt_version).bind(attempt_status).bind(result).bind(now)
        .bind(&input.error_code).bind(retryable).bind(phase).execute(&mut **tx).await?;
    if changed.rows_affected() != 1 {
        return Err(CHANGED);
    }
    let execution_status = if retry { "waiting" } else { attempt_status };
    let changed = sqlx::query(
        "UPDATE executions SET status=$3,result=$4,
          ended_at=CASE WHEN $3='waiting' THEN ended_at ELSE $5 END,
          queued_at=CASE WHEN $3='waiting' THEN $5 ELSE queued_at END,
          timeout_at=CASE WHEN $3='waiting' THEN NULL ELSE timeout_at END,
          row_version=row_version+1 WHERE id=$1 AND row_version=$2 AND status='running'",
    )
    .bind(ctx.execution)
    .bind(ctx.execution_version)
    .bind(execution_status)
    .bind(if retry { None } else { result })
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(CHANGED);
    }
    if result.is_some() && ctx.cancelled {
        let changed = sqlx::query(
            "UPDATE executions SET cancel_deadline_at=NULL,cancel_delivery_delayed=true,
              cancel_delivery_note='取消请求未能及时送达',row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND cancel_requested_at IS NOT NULL",
        )
        .bind(ctx.execution)
        .bind(ctx.execution_version + 1)
        .execute(&mut **tx)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(Error::Conflict(
                "attempt_result_conflict",
                "Cancellation delivery changed concurrently",
            ));
        }
    }
    let released = sqlx::query(
        "UPDATE execution_leases SET released_at=$4,row_version=row_version+1
         WHERE id=$1 AND row_version=$2 AND owner_kind='execution_attempt' AND owner_id=$3 AND released_at IS NULL",
    ).bind(input.lease_id).bind(input.lease_version).bind(attempt).bind(now).execute(&mut **tx).await?;
    if released.rows_affected() != 1 {
        return Err(Error::Conflict(
            "attempt_lease_changed",
            "Execution lease changed concurrently",
        ));
    }
    sqlx::query(
        "UPDATE commands SET status='superseded',acknowledged_at=$2,row_version=row_version+1
        WHERE attempt_id=$1 AND status='pending'",
    )
    .bind(attempt)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    let retry_id = if retry {
        let frozen = FrozenExecution {
            execution_id: ctx.execution,
            snapshot_id: row.try_get("id")?,
            terminal_id: row.try_get("terminal_id")?,
            target_device_id: row.try_get("target_device_id")?,
            schema_version: row.try_get::<i32, _>("schema_version")? as u32,
            source_module: row.try_get("source_module")?,
            logical_content_id: row.try_get("logical_content_id")?,
            revision_id: row.try_get("revision_id")?,
            manifest_hash: row.try_get("manifest_hash")?,
            manifest: decode_json(&row, "manifest")?,
            parameters: decode_json(&row, "parameters")?,
            capability_requirements: decode_json(&row, "capability_requirements")?,
            timeout_seconds: row.try_get::<i32, _>("timeout_seconds")? as u32,
            max_retries: max_retries as u32,
            record_video: row.try_get("record_video")?,
        };
        if frozen.terminal_id != terminal {
            return Err(MISSING);
        }
        Some(
            persist_queued(tx, &frozen, attempt_no + 1, now)
                .await?
                .attempt,
        )
    } else {
        settle_task(tx, ctx.task, kind == Kind::Cancelled, correlation, now).await?;
        None
    };
    Ok((execution_status, attempt_status, retry_id))
}

fn decode_json<T: serde::de::DeserializeOwned>(
    row: &sqlx::postgres::PgRow,
    name: &str,
) -> Result<T, Error> {
    serde_json::from_value(row.try_get(name)?).map_err(|_| Error::Unexpected)
}

fn response(
    report: Uuid,
    disposition: &str,
    execution: &str,
    attempt: &str,
    retry: Option<Uuid>,
) -> Value {
    json!({"report_id":report,"disposition":disposition,"execution_status":execution,"attempt_status":attempt,
           "retry_attempt_id":retry})
}

pub(super) fn diagnostic_size(value: &Value) -> usize {
    crate::json_wire::default_python_size(value)
}

pub(super) fn conditional_skips(diagnostic: Option<&Map<String, Value>>) -> Vec<Value> {
    let mut found = Vec::new();
    let Some(modules) = diagnostic
        .and_then(|value| value.get("modules"))
        .and_then(Value::as_array)
    else {
        return found;
    };
    for (module, value) in modules.iter().enumerate() {
        let Some(skips) = value["result"]["conditional_skips"].as_array() else {
            continue;
        };
        for (index, skip) in skips.iter().enumerate() {
            let Some(skip) = skip.as_object() else {
                continue;
            };
            let mut item = json!({"diagnostic_pointer":format!("/modules/{module}/result/conditional_skips/{index}"),
                "module_number":module+1});
            for (input, output) in [
                ("module_number", "module_number"),
                ("module_step_number", "module_step_number"),
                ("trigger_step_number", "step_number"),
                ("target_step_number", "target_step_number"),
            ] {
                if let Some(number) = skip
                    .get(input)
                    .and_then(Value::as_u64)
                    .filter(|number| *number > 0)
                {
                    item[output] = json!(number);
                }
            }
            for (key, allowed) in [
                ("mode", ["numeric", "image"]),
                ("operator", ["gt", "lt"]),
                ("scope", ["current", "until_step"]),
            ] {
                if let Some(value) = skip
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|value| allowed.contains(value))
                {
                    item[key] = json!(value);
                }
            }
            for key in ["value", "threshold"] {
                if let Some(value) = skip
                    .get(key)
                    .filter(|value| value.as_f64().is_some_and(|number| number.abs() <= 1e100))
                {
                    item[key] = value.clone();
                }
            }
            if let Some(capture) = skip
                .get("capture")
                .and_then(|value| value.get("artifact_id"))
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<Uuid>().ok())
            {
                item["capture_id"] = json!(capture);
            }
            found.push(item);
        }
    }
    found
}
