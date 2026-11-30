use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::receipt::{self, REUSED_REPORT};
use super::{Error, PermitSigner, lock_report, one, permit, record_event, report_hash};

const NOT_ACCEPTED: Error = Error::Conflict(
    "attempt_package_not_accepted",
    "Attempt package is not accepted",
);
const INCOMPLETE: Error =
    Error::Conflict("attempt_state_incomplete", "Attempt state is incomplete");
const REPLAY_INCOMPLETE: Error = Error::Conflict(
    "attempt_start_state_incomplete",
    "Start state is incomplete",
);
const CHANGED: Error = Error::Conflict("attempt_start_conflict", "Attempt changed concurrently");
const BUSY: Error = Error::Conflict("execution_resource_busy", "Execution resource is busy");
const BINDING: Error = Error::Conflict(
    "offline_permit_binding_mismatch",
    "Offline permit is invalid",
);
const SKEW: TimeDelta = TimeDelta::minutes(5);
const GRACE: TimeDelta = TimeDelta::seconds(60);

#[derive(Deserialize)]
pub(crate) struct StartInput {
    #[serde(default = "one")]
    pub protocol_version: u32,
    report_id: Uuid,
    package_id: Uuid,
    offline_permit_id: Uuid,
    pub offline_permit_token: String,
    occurred_at: DateTime<Utc>,
}

pub(crate) async fn start(
    pool: &PgPool,
    signer: &PermitSigner,
    terminal: Uuid,
    attempt: Uuid,
    input: StartInput,
    correlation: Uuid,
) -> Result<Value, Error> {
    let now = Utc::now();
    let report = input.report_id;
    let package = input.package_id;
    let digest = report_hash(&json!({"attempt_id":attempt,"package_id":package,
        "offline_permit_id":input.offline_permit_id}));
    let mut tx = pool.begin().await?;
    lock_report(&mut tx, terminal, report).await?;
    if let Some((previous_attempt, saved_digest, disposition)) =
        sqlx::query_as::<_, (Uuid, String, String)>(
            "SELECT attempt_id, payload_hash, disposition FROM terminal_reports WHERE terminal_id = $1 AND report_id = $2",
        ).bind(terminal).bind(report).fetch_optional(&mut *tx).await?
    {
        if saved_digest != digest { return Err(REUSED_REPORT); }
        let (execution, attempt, lease, version, expires) =
            sqlx::query_as::<_, (String, String, Uuid, i32, DateTime<Utc>)>(
                "SELECT e.status,a.status,l.id,l.row_version,l.expires_at FROM execution_attempts a
                 JOIN executions e ON e.id = a.execution_id JOIN execution_leases l ON l.id = a.lease_id
                 WHERE a.id = $1",
            ).bind(previous_attempt).fetch_optional(&mut *tx).await?.ok_or(REPLAY_INCOMPLETE)?;
        tx.commit().await?;
        return Ok(wire(report, &disposition, &execution, &attempt, (lease, version, expires)));
    }

    let ctx = match receipt::context(&mut tx, terminal, package, attempt).await {
        Ok(ctx) => ctx,
        Err(Error::Missing("task_package_not_found", _)) => return Err(NOT_ACCEPTED),
        Err(Error::Conflict("task_package_state_incomplete", _)) => return Err(INCOMPLETE),
        Err(error) => return Err(error),
    };
    if ctx.package_status != "accepted" {
        return Err(NOT_ACCEPTED);
    }
    let timeout = sqlx::query_scalar::<_, i32>(
        "SELECT timeout_seconds FROM execution_snapshots WHERE execution_id = $1",
    )
    .bind(ctx.execution)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(INCOMPLETE)?;
    let permit = permit::existing(&mut tx, attempt).await?.ok_or(BINDING)?;
    if permit.id != input.offline_permit_id
        || permit.terminal != terminal
        || permit.package != package
        || permit.execution != ctx.execution
        || permit.target != ctx.target
        || permit.hash != ctx.package_hash
    {
        return Err(BINDING);
    }
    if permit.status != "issued" {
        return Err(Error::Conflict(
            "offline_permit_not_usable",
            "Offline permit is not usable",
        ));
    }
    if now >= permit.expires_at || input.occurred_at >= permit.expires_at {
        return Err(Error::Conflict(
            "offline_permit_expired",
            "Offline permit has expired",
        ));
    }
    if input.occurred_at < permit.issued_at - SKEW || input.occurred_at > now + SKEW {
        return Err(Error::Conflict(
            "offline_start_time_invalid",
            "Offline start time is outside the accepted range",
        ));
    }
    if !signer.verify(&permit, &input.offline_permit_token) {
        return Err(Error::Conflict(
            "offline_permit_invalid",
            "Offline permit is invalid",
        ));
    }
    let changed = sqlx::query(
        "UPDATE offline_start_permits SET status = 'consumed', consumed_at = $3,
           consumed_start_report_id = $4, row_version = row_version + 1
         WHERE id = $1 AND row_version = $2 AND status = 'issued'",
    )
    .bind(permit.id)
    .bind(permit.row_version)
    .bind(now)
    .bind(report)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(Error::Conflict(
            "offline_permit_consume_conflict",
            "Offline permit changed",
        ));
    }
    if ctx.attempt_status != "queued" {
        return Err(Error::Conflict(
            "invalid_execution_attempt_transition",
            "Attempt cannot move to running",
        ));
    }
    if ctx.execution_status != "queued" {
        return Err(Error::Conflict(
            "invalid_execution_transition",
            "Execution cannot move to running",
        ));
    }

    let timeout_at = input.occurred_at + TimeDelta::seconds(i64::from(timeout));
    let lease_expires = (now + GRACE).max(timeout_at + GRACE);
    let lease = allocate_lease(&mut tx, terminal, ctx.target, attempt, now, lease_expires).await?;
    let changed_attempt = sqlx::query(
        "UPDATE execution_attempts SET status = 'running', result = NULL, error_code = NULL,
           retryable = NULL, failure_phase = NULL, started_at = $3, lease_id = $4, row_version = row_version + 1
         WHERE id = $1 AND row_version = $2 AND status = 'queued'",
    ).bind(attempt).bind(ctx.attempt_version).bind(input.occurred_at).bind(lease).execute(&mut *tx).await?;
    let changed_execution = sqlx::query(
        "UPDATE executions SET status = 'running', result = NULL, started_at = $3, timeout_at = $4,
           row_version = row_version + 1 WHERE id = $1 AND row_version = $2 AND status = 'queued'",
    )
    .bind(ctx.execution)
    .bind(ctx.execution_version)
    .bind(input.occurred_at)
    .bind(timeout_at)
    .execute(&mut *tx)
    .await?;
    if changed_attempt.rows_affected() != 1 || changed_execution.rows_affected() != 1 {
        return Err(CHANGED);
    }
    sqlx::query(
        "INSERT INTO terminal_reports (terminal_id,report_id,report_kind,disposition,attempt_id,package_id,
           lease_id,payload_hash,occurred_at,received_at)
         VALUES ($1,$2,'attempt_start','accepted',$3,$4,$5,$6,$7,$8)",
    ).bind(terminal).bind(report).bind(attempt).bind(package).bind(lease).bind(digest)
        .bind(input.occurred_at).bind(now).execute(&mut *tx).await?;
    for (kind, id) in [("execution_attempt", attempt), ("execution", ctx.execution)] {
        sqlx::query(
            "INSERT INTO state_transitions (id,aggregate_type,aggregate_id,from_status,to_status,
               actor_type,reason_code,correlation_id,occurred_at)
             VALUES (gen_random_uuid(),$1,$2,'queued','running','terminal',$1||'_running',$3,$4)",
        )
        .bind(kind)
        .bind(id)
        .bind(correlation)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    record_event(
        &mut tx,
        ("execution.started.v1", "execution", ctx.execution),
        correlation,
        now,
        "execution_attempt_started",
        json!({"terminal_id":terminal,"attempt_id":attempt,
        "execution_id":ctx.execution,"lease_id":lease,"lease_version":1}),
    )
    .await?;
    tx.commit().await?;
    Ok(wire(
        report,
        "accepted",
        "running",
        "running",
        (lease, 1, lease_expires),
    ))
}

async fn allocate_lease(
    tx: &mut Transaction<'_, Postgres>,
    terminal: Uuid,
    target: Option<Uuid>,
    attempt: Uuid,
    now: DateTime<Utc>,
    expires: DateTime<Utc>,
) -> Result<Uuid, Error> {
    let head = sqlx::query_scalar::<_, Uuid>(
        "SELECT a.id FROM execution_attempts a JOIN executions e ON e.id = a.execution_id
         JOIN task_packages p ON p.attempt_id = a.id
         WHERE a.status = 'queued' AND a.available_at <= $3 AND e.status = 'queued' AND p.status = 'accepted'
           AND (e.terminal_id = $1 OR e.target_device_id = $2::uuid)
         ORDER BY a.available_at,a.enqueued_at,a.id LIMIT 1",
    ).bind(terminal).bind(target).bind(now).fetch_optional(&mut **tx).await?;
    if head != Some(attempt) {
        return Err(Error::Conflict(
            "attempt_not_next_in_queue",
            "Attempt is not next in FIFO queue",
        ));
    }
    sqlx::query(
        "UPDATE execution_leases SET released_at = $3, row_version = row_version + 1
         WHERE (terminal_id = $1 OR target_device_id = $2::uuid) AND released_at IS NULL AND expires_at <= $3",
    ).bind(terminal).bind(target).bind(now).execute(&mut **tx).await?;
    // Partial unique indexes for the terminal and target fence concurrent starts.
    let lease = Uuid::new_v4();
    let created = sqlx::query(
        "INSERT INTO execution_leases (id,terminal_id,target_device_id,lease_kind,owner_kind,owner_id,
           acquired_at,expires_at,row_version)
         VALUES ($1,$2,$3,'execution','execution_attempt',$4,$5,$6,1) ON CONFLICT DO NOTHING",
    ).bind(lease).bind(terminal).bind(target).bind(attempt).bind(now).bind(expires).execute(&mut **tx).await?;
    if created.rows_affected() != 1 {
        return Err(BUSY);
    }
    Ok(lease)
}

fn wire(
    report: Uuid,
    disposition: &str,
    execution: &str,
    attempt: &str,
    lease: (Uuid, i32, DateTime<Utc>),
) -> Value {
    json!({"report_id": report,"disposition":disposition,"execution_status":execution,
        "attempt_status":attempt,"lease_id":lease.0,"lease_version":lease.1,"lease_expires_at":lease.2})
}
