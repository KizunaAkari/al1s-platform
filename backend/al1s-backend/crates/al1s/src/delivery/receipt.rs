use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use super::{
    Error, MISSING_COMMAND, PermitSigner, lock_report, one, permit, record_event, report_hash,
};
use crate::scheduler::settle_task;

pub(super) const MISSING_PACKAGE: Error =
    Error::Missing("task_package_not_found", "Task Package not found");
pub(super) const INCOMPLETE: Error = Error::Conflict(
    "task_package_state_incomplete",
    "Task package state is incomplete",
);
pub(super) const REUSED_REPORT: Error = Error::Conflict(
    "terminal_report_reused",
    "Report ID was reused with another payload",
);

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Disposition {
    Accepted,
    Duplicate,
    Rejected,
}

impl Disposition {
    fn name(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Duplicate => "duplicate",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct ReceiptInput {
    #[serde(default = "one")]
    pub protocol_version: u32,
    report_id: Uuid,
    command_id: Option<Uuid>,
    attempt_id: Uuid,
    disposition: Disposition,
    pub rejection_code: Option<String>,
    pub diagnostic: Option<String>,
    occurred_at: DateTime<Utc>,
}

pub(super) struct Context {
    pub execution: Uuid,
    pub task: Uuid,
    pub target: Option<Uuid>,
    pub execution_status: String,
    pub execution_version: i32,
    pub cancelled: bool,
    pub attempt_status: String,
    pub attempt_version: i32,
    pub package_status: String,
    pub package_version: i32,
    pub package_hash: String,
    package_target: Option<Uuid>,
    package_protocol: i32,
    delivery_count: i32,
}

pub(super) async fn context(
    tx: &mut Transaction<'_, Postgres>,
    terminal: Uuid,
    package: Uuid,
    attempt: Uuid,
) -> Result<Context, Error> {
    let execution = sqlx::query_scalar::<_, Uuid>(
        "SELECT execution_id FROM task_packages WHERE id = $1 AND terminal_id = $2 AND attempt_id = $3",
    ).bind(package).bind(terminal).bind(attempt).fetch_optional(&mut **tx).await?.ok_or(MISSING_PACKAGE)?;
    let row = sqlx::query(
        "SELECT terminal_id, task_request_id, target_device_id, status, row_version,
            cancel_requested_at IS NOT NULL AS cancelled FROM executions WHERE id = $1 FOR UPDATE",
    )
    .bind(execution)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(INCOMPLETE)?;
    let (attempt_status, attempt_version) = sqlx::query_as::<_, (String, i32)>(
        "SELECT status, row_version FROM execution_attempts WHERE id = $1 AND execution_id = $2 FOR UPDATE",
    ).bind(attempt).bind(execution).fetch_optional(&mut **tx).await?.ok_or(INCOMPLETE)?;
    let (package_status, package_version, package_hash, package_protocol, delivery_count, package_target) =
        sqlx::query_as::<_, (String, i32, String, i32, i32, Option<Uuid>)>(
            "SELECT status, row_version, package_hash, protocol_version, delivery_attempt_count, target_device_id
             FROM task_packages WHERE id = $1 AND terminal_id = $2 AND attempt_id = $3 FOR UPDATE",
        ).bind(package).bind(terminal).bind(attempt).fetch_optional(&mut **tx).await?.ok_or(MISSING_PACKAGE)?;
    if row.try_get::<Uuid, _>("terminal_id")? != terminal {
        return Err(Error::Missing(
            "execution_attempt_not_found",
            "Execution Attempt not found",
        ));
    }
    Ok(Context {
        execution,
        task: row.try_get("task_request_id")?,
        target: row.try_get("target_device_id")?,
        execution_status: row.try_get("status")?,
        execution_version: row.try_get("row_version")?,
        cancelled: row.try_get("cancelled")?,
        attempt_status,
        attempt_version,
        package_status,
        package_version,
        package_hash,
        package_protocol,
        delivery_count,
        package_target,
    })
}

pub(crate) async fn receive(
    pool: &PgPool,
    signer: &PermitSigner,
    terminal: Uuid,
    package: Uuid,
    input: ReceiptInput,
    correlation: Uuid,
) -> Result<Value, Error> {
    let now = Utc::now();
    let report = input.report_id;
    let attempt = input.attempt_id;
    let disposition = input.disposition.name();
    let digest = report_hash(&json!({"package_id":package, "attempt_id":attempt,
        "command_id":input.command_id,"disposition":disposition,
        "rejection_code":input.rejection_code,"diagnostic":input.diagnostic}));
    let mut tx = pool.begin().await?;
    lock_report(&mut tx, terminal, report).await?;
    if let Some((previous_package, previous_digest, previous_disposition, previous_error)) =
        sqlx::query_as::<_, (Option<Uuid>, String, String, Option<String>)>(
            "SELECT package_id,payload_hash,disposition,error_code FROM terminal_reports
             WHERE terminal_id = $1 AND report_id = $2",
        )
        .bind(terminal)
        .bind(report)
        .fetch_optional(&mut *tx)
        .await?
    {
        if previous_digest != digest {
            return Err(REUSED_REPORT);
        }
        if previous_package != Some(package) {
            return Err(Error::Conflict(
                "terminal_report_reused",
                "Report ID belongs to another package",
            ));
        }
        let ctx = context(&mut tx, terminal, package, attempt).await?;
        let grant = permit::existing(&mut tx, attempt)
            .await?
            .as_ref()
            .map(|permit| signer.grant(permit));
        tx.commit().await?;
        return Ok(
            json!({"report_id":report,"disposition":previous_disposition,"package_status":ctx.package_status,
           "execution_status":ctx.execution_status,"rejection_code":previous_error,"offline_start_permit":grant}),
        );
    }
    let mut ctx = context(&mut tx, terminal, package, attempt).await?;
    if let Some(command) = input.command_id {
        let accepted = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM commands WHERE id = $1 AND terminal_id = $2 AND package_id = $3
             AND attempt_id = $4 FOR UPDATE",
        )
        .bind(command)
        .bind(terminal)
        .bind(package)
        .bind(attempt)
        .fetch_optional(&mut *tx)
        .await?;
        if accepted.is_none() {
            return Err(MISSING_COMMAND);
        }
    }
    let grant = if matches!(input.disposition, Disposition::Rejected) {
        let code = input.rejection_code.as_deref().ok_or(Error::Invalid(
            "terminal_rejection_code_required",
            "Rejected package receipt requires a stable rejection code",
        ))?;
        reject(
            &mut tx,
            (terminal, package, attempt),
            &mut ctx,
            code,
            input.diagnostic.as_deref(),
            correlation,
            now,
        )
        .await?;
        None
    } else {
        accept(&mut tx, package, &mut ctx, now).await?;
        let required = if let Some(previous) = permit::existing(&mut tx, attempt).await? {
            signer.grant(&previous)
        } else {
            if ctx.cancelled {
                return Err(Error::Conflict(
                    "offline_permit_cancelled",
                    "Cancelled execution cannot receive an offline start permit",
                ));
            }
            permit::issue(
                &mut tx,
                signer,
                &permit::Permit {
                    id: Uuid::new_v4(),
                    attempt,
                    package,
                    execution: ctx.execution,
                    terminal,
                    target: ctx.package_target,
                    hash: ctx.package_hash,
                    version: 1,
                    digest: String::new(),
                    status: "issued".to_owned(),
                    issued_at: now,
                    expires_at: now + signer.ttl,
                    row_version: 1,
                },
            )
            .await?
        };
        sqlx::query(
            "UPDATE commands SET status = 'superseded', acknowledged_at = $3, row_version = row_version + 1
             WHERE attempt_id = $1 AND status = 'pending' AND ($2::uuid IS NULL OR id <> $2)",
        ).bind(attempt).bind(input.command_id).bind(now).execute(&mut *tx).await?;
        Some(required)
    };
    if let Some(command) = input.command_id {
        sqlx::query(
            "UPDATE commands SET status = 'acknowledged', acknowledged_at = $2, row_version = row_version + 1
             WHERE id = $1 AND status = 'pending'",
        ).bind(command).bind(now).execute(&mut *tx).await?;
    }
    sqlx::query(
        "INSERT INTO terminal_reports (terminal_id,report_id,report_kind,disposition,command_id,attempt_id,
           package_id,error_code,diagnostic,payload_hash,occurred_at,received_at)
         VALUES ($1,$2,'package_receipt',$3,$4,$5,$6,$7,$8,$9,$10,$11)",
    ).bind(terminal).bind(report).bind(disposition).bind(input.command_id).bind(attempt).bind(package)
        .bind(&input.rejection_code).bind(&input.diagnostic).bind(digest).bind(input.occurred_at)
        .bind(now).execute(&mut *tx).await?;
    let event = if matches!(input.disposition, Disposition::Rejected) {
        "task_package.rejected.v1"
    } else {
        "task_package.accepted.v1"
    };
    let reason = input
        .rejection_code
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or("task_package_accepted");
    record_event(&mut tx, (event, "task_package", package), correlation, now, reason,
        json!({"terminal_id":terminal,"attempt_id":attempt,"package_id":package,"disposition":disposition,
               "rejection_code":input.rejection_code,"diagnostic":input.diagnostic})).await?;
    tx.commit().await?;
    Ok(
        json!({"report_id":report,"disposition":disposition,"package_status":ctx.package_status,
       "execution_status":ctx.execution_status,"rejection_code":input.rejection_code,"offline_start_permit":grant}),
    )
}

async fn accept(
    tx: &mut Transaction<'_, Postgres>,
    package: Uuid,
    ctx: &mut Context,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    if ctx.package_status == "accepted" {
        return Ok(());
    }
    if ctx.package_status != "available" {
        return Err(Error::Conflict(
            "task_package_not_available",
            "Task package is not available",
        ));
    }
    if ctx.execution_status != "waiting" && ctx.execution_status != "running" {
        return Err(Error::Conflict(
            "invalid_execution_transition",
            "Execution cannot move to queued",
        ));
    }
    const FAILURE: Error = Error::Conflict(
        "task_package_accept_conflict",
        "Task package changed concurrently",
    );
    let update = sqlx::query("UPDATE task_packages SET status = 'accepted', accepted_at = $3, row_version = row_version + 1
        WHERE id = $1 AND row_version = $2 AND status = 'available'")
        .bind(package).bind(ctx.package_version).bind(now).execute(&mut **tx).await?;
    if update.rows_affected() != 1 {
        return Err(FAILURE);
    }
    let update = sqlx::query(
        "UPDATE executions SET status = 'queued', result = NULL, queued_at = $3,
        timeout_at = NULL, row_version = row_version + 1 WHERE id = $1 AND row_version = $2",
    )
    .bind(ctx.execution)
    .bind(ctx.execution_version)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if update.rows_affected() != 1 {
        return Err(FAILURE);
    }
    ctx.package_status = "accepted".to_owned();
    ctx.execution_status = "queued".to_owned();
    Ok(())
}

async fn reject(
    tx: &mut Transaction<'_, Postgres>,
    ids: (Uuid, Uuid, Uuid),
    ctx: &mut Context,
    code: &str,
    diagnostic: Option<&str>,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let (terminal, package, attempt) = ids;
    let disposition = match code {
        "PACKAGE_DOWNLOAD_TIMEOUT"
        | "PACKAGE_DOWNLOAD_INTERRUPTED"
        | "RESOURCE_HASH_MISMATCH"
        | "NETWORK_UNSTABLE" => "retryable_wait",
        "TARGET_DEVICE_UNAVAILABLE"
        | "TERMINAL_RESOURCE_BUSY"
        | "INSUFFICIENT_STORAGE"
        | "TEMPORARY_STORAGE_UNAVAILABLE" => "blocked_wait",
        "PROTOCOL_VERSION_UNSUPPORTED"
        | "PACKAGE_SCHEMA_UNSUPPORTED"
        | "SNAPSHOT_SCHEMA_UNSUPPORTED"
        | "PACKAGE_MANIFEST_INVALID"
        | "CAPABILITY_MISMATCH"
        | "RESOURCE_VARIANT_UNSUPPORTED"
        | "REQUIRED_RESOURCE_MISSING" => "permanent_failure",
        _ => return Err(Error::Unexpected),
    };
    let exhausted = disposition == "retryable_wait" && ctx.delivery_count >= 8;
    let permanent = exhausted || disposition == "permanent_failure";
    let next = now + TimeDelta::seconds((5_i64 << (ctx.delivery_count - 1).clamp(0, 8)).min(900));
    let new_status = if permanent {
        "delivery_failed"
    } else {
        "available"
    };
    let update = sqlx::query(
        "UPDATE task_packages SET status = $3, delivery_attempt_count = delivery_attempt_count + 1,
            next_delivery_at = $4, last_rejection_disposition = $5, last_rejection_code = $6,
            last_rejection_diagnostic = $7, failed_at = $8, row_version = row_version + 1
         WHERE id = $1 AND row_version = $2 AND status = 'available'",
    )
    .bind(package)
    .bind(ctx.package_version)
    .bind(new_status)
    .bind(next)
    .bind(disposition)
    .bind(code)
    .bind(diagnostic)
    .bind(permanent.then_some(now))
    .execute(&mut **tx)
    .await?;
    if update.rows_affected() != 1 {
        return Err(Error::Conflict(
            "task_package_reject_conflict",
            "Task package changed concurrently",
        ));
    }
    ctx.package_status = new_status.to_owned();
    if permanent {
        let error = if exhausted {
            "DELIVERY_RETRY_EXHAUSTED"
        } else {
            code
        };
        settle_delivery_failure(tx, ctx, attempt, error, correlation, now).await?;
        ctx.execution_status = "ended".to_owned();
    } else if disposition == "retryable_wait" {
        sqlx::query(
            "INSERT INTO commands (id,terminal_id,command_kind,package_id,attempt_id,delivery_no,status,
              payload,available_at,created_at,row_version)
             VALUES (gen_random_uuid(),$1,'task_package_available',$2,$3,$4,'pending',$5,$6,$7,1)",
        ).bind(terminal).bind(package).bind(attempt).bind(ctx.delivery_count + 1)
            .bind(json!({"protocol_version":ctx.package_protocol,"package_id":package,"package_hash":ctx.package_hash}))
            .bind(next).bind(now).execute(&mut **tx).await?;
    }
    Ok(())
}

pub(super) async fn settle_delivery_failure(
    tx: &mut Transaction<'_, Postgres>,
    ctx: &Context,
    attempt: Uuid,
    error: &str,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    if !matches!(ctx.attempt_status.as_str(), "queued" | "running") {
        return Err(Error::Conflict(
            "invalid_execution_attempt_transition",
            "Attempt cannot move to ended",
        ));
    }
    if !matches!(
        ctx.execution_status.as_str(),
        "waiting" | "queued" | "running"
    ) {
        return Err(Error::Conflict(
            "invalid_execution_transition",
            "Execution cannot move to ended",
        ));
    }
    let changed_attempt = sqlx::query(
        "UPDATE execution_attempts SET status = 'ended', result = 'failure', ended_at = $3,
            error_code = $4, retryable = false, failure_phase = 'delivery', row_version = row_version + 1
         WHERE id = $1 AND row_version = $2",
    ).bind(attempt).bind(ctx.attempt_version).bind(now).bind(error).execute(&mut **tx).await?;
    let changed_execution = sqlx::query(
        "UPDATE executions SET status = 'ended', result = 'failure', ended_at = $3, row_version = row_version + 1
         WHERE id = $1 AND row_version = $2",
    ).bind(ctx.execution).bind(ctx.execution_version).bind(now).execute(&mut **tx).await?;
    if changed_attempt.rows_affected() != 1 || changed_execution.rows_affected() != 1 {
        return Err(Error::Conflict(
            "delivery_failure_conflict",
            "Delivery failure changed concurrently",
        ));
    }
    settle_task(tx, ctx.task, false, correlation, now).await?;
    Ok(())
}
