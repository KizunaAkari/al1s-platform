use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Error, lock_report, one, permit, receipt, record_event, report_hash, terminal_transition,
};
use crate::lineup::{Catalog, records};

const MISSING: Error = Error::Missing("execution_attempt_not_found", "Execution Attempt not found");
const EXPIRED: &str = "offline_permit_expired";

#[derive(Deserialize)]
pub(crate) struct PrestartInput {
    #[serde(default = "one")]
    pub protocol_version: u32,
    report_id: Uuid,
    package_id: Uuid,
    offline_permit_id: Uuid,
    occurred_at: DateTime<Utc>,
}

pub(crate) async fn settle_prestart(
    pool: &PgPool,
    catalog: &Catalog,
    terminal: Uuid,
    attempt: Uuid,
    input: PrestartInput,
    correlation: Uuid,
) -> Result<Value, Error> {
    let now = Utc::now();
    let report = input.report_id;
    let package = input.package_id;
    let digest = report_hash(&json!({"attempt_id":attempt,"package_id":package,
        "permit_id":input.offline_permit_id,"reason":EXPIRED}));
    let mut tx = pool.begin().await?;
    lock_report(&mut tx, terminal, report).await?;
    let mut ctx = receipt::context(&mut tx, terminal, package, attempt)
        .await
        .map_err(|error| match error {
            Error::Missing(..) | Error::Conflict("task_package_state_incomplete", _) => MISSING,
            other => other,
        })?;
    let task = sqlx::query_scalar::<_, String>(
        "SELECT lifecycle_status FROM task_requests WHERE id = $1 FOR UPDATE",
    )
    .bind(ctx.task)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(MISSING)?;
    if let Some((kind, disposition, saved_attempt, saved_package, lease, saved_digest)) =
        sqlx::query_as::<_, (String,String,Uuid,Option<Uuid>,Option<Uuid>,String)>(
            "SELECT report_kind,disposition,attempt_id,package_id,lease_id,payload_hash FROM terminal_reports
             WHERE terminal_id = $1 AND report_id = $2",
        ).bind(terminal).bind(report).fetch_optional(&mut *tx).await?
    {
        if kind != "attempt_result" || saved_attempt != attempt || saved_package != Some(package)
            || lease.is_some() || saved_digest != digest
        {
            return Err(Error::Conflict("terminal_report_reused", "Report ID belongs to another result"));
        }
        tx.commit().await?;
        return Ok(response(report, &disposition, &ctx));
    }
    const BINDING: Error = Error::Conflict(
        "offline_permit_binding_mismatch",
        "Offline permit is invalid",
    );
    let permit = permit::existing(&mut tx, attempt).await?.ok_or(BINDING)?;
    if permit.id != input.offline_permit_id
        || permit.terminal != terminal
        || permit.package != package
        || permit.execution != ctx.execution
        || permit.hash != ctx.package_hash
    {
        return Err(BINDING);
    }
    if now < permit.expires_at {
        return Err(Error::Conflict(
            "offline_permit_not_expired",
            "Offline permit is still valid",
        ));
    }
    let cancelled = ctx.package_status == "accepted"
        && ctx.attempt_status == "cancelled"
        && ctx.execution_status == "cancelled"
        && matches!(task.as_str(), "cancelled" | "terminated")
        && !ctx.cancelled
        && matches!(permit.status.as_str(), "issued" | "revoked")
        && !sqlx::query_scalar::<_, bool>(
            "SELECT a.started_at IS NOT NULL OR e.started_at IS NOT NULL FROM execution_attempts a
             JOIN executions e ON e.id = a.execution_id WHERE a.id = $1",
        )
        .bind(attempt)
        .fetch_one(&mut *tx)
        .await?;
    let (disposition, error) = if cancelled {
        ("stale", "task_cancelled")
    } else {
        if ctx.package_status != "accepted"
            || ctx.attempt_status != "queued"
            || ctx.execution_status != "queued"
            || ctx.cancelled
            || permit.status != "issued"
        {
            return Err(Error::Conflict(
                "prestart_not_settleable",
                "Attempt is no longer queued",
            ));
        }
        let changed_package = sqlx::query(
            "UPDATE task_packages SET status = 'cancelled', failed_at = $3, row_version = row_version + 1
             WHERE id = $1 AND row_version = $2 AND status = 'accepted'",
        ).bind(package).bind(ctx.package_version).bind(now).execute(&mut *tx).await?;
        let changed_permit = sqlx::query(
            "UPDATE offline_start_permits SET status = 'revoked', revoked_at = $3, row_version = row_version + 1
             WHERE id = $1 AND row_version = $2 AND status = 'issued'",
        ).bind(permit.id).bind(permit.row_version).bind(now).execute(&mut *tx).await?;
        if changed_package.rows_affected() != 1 || changed_permit.rows_affected() != 1 {
            return Err(Error::Conflict(
                "prestart_settlement_conflict",
                "Delivery changed concurrently",
            ));
        }
        receipt::settle_delivery_failure(&mut tx, &ctx, attempt, EXPIRED, correlation, now).await?;
        sqlx::query("UPDATE commands SET status = 'superseded', acknowledged_at = $2, row_version = row_version + 1
            WHERE attempt_id = $1 AND status = 'pending'").bind(attempt).bind(now).execute(&mut *tx).await?;
        for (kind, id) in [("execution_attempt", attempt), ("execution", ctx.execution)] {
            terminal_transition(&mut tx, (kind, id), ("queued", "ended"), correlation, now).await?;
        }
        record_event(&mut tx, ("execution.prestart_permit_expired.v1","execution",ctx.execution),
            correlation, now, EXPIRED, json!({"terminal_id":terminal,"attempt_id":attempt,"package_id":package,"report_id":report})).await?;
        ctx.execution_status = "ended".to_owned();
        ctx.attempt_status = "ended".to_owned();
        ("accepted", EXPIRED)
    };
    sqlx::query(
        "INSERT INTO terminal_reports (terminal_id,report_id,report_kind,disposition,attempt_id,
           package_id,error_code,payload_hash,occurred_at,received_at)
         VALUES ($1,$2,'attempt_result',$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(terminal)
    .bind(report)
    .bind(disposition)
    .bind(attempt)
    .bind(package)
    .bind(error)
    .bind(digest)
    .bind(input.occurred_at)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if disposition == "accepted" {
        records::refresh_for_attempt(&mut tx, catalog, attempt).await?;
    }
    tx.commit().await?;
    Ok(response(report, disposition, &ctx))
}

fn response(report: Uuid, disposition: &str, ctx: &receipt::Context) -> Value {
    json!({"report_id":report,"disposition":disposition,"execution_status":ctx.execution_status,
           "attempt_status":ctx.attempt_status})
}
