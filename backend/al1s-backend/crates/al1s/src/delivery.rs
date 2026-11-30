mod permit;
mod prestart;
mod receipt;
mod result;
mod start;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/delivery.rs"]
mod delivery_tests;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/delivery_lineup.rs"]
mod lineup_tests;

pub(crate) use permit::PermitSigner;
pub(crate) use prestart::{PrestartInput, settle_prestart};
pub(crate) use receipt::{ReceiptInput, receive};
pub(crate) use result::{ResultInput, receive_result};
pub(crate) use start::{StartInput, start};

use al1s_maa::canonical_json;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::scheduler::settle_task;

#[derive(Debug)]
pub(crate) enum Error {
    Invalid(&'static str, &'static str),
    Missing(&'static str, &'static str),
    Conflict(&'static str, &'static str),
    Database(sqlx::Error),
    Unexpected,
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

const MISSING_COMMAND: Error =
    Error::Missing("terminal_command_not_found", "Terminal Command not found");
const NO_EXECUTION: Error = Error::Conflict(
    "execution_cancel_missing",
    "Execution has no pending cancellation",
);
const CHANGED_EXECUTION: Error = Error::Conflict(
    "execution_cancel_conflict",
    "Execution changed concurrently",
);
const CHANGED_DELIVERY: Error =
    Error::Conflict("execution_cancel_conflict", "Delivery changed concurrently");

#[derive(Serialize)]
pub(crate) struct Command {
    command_id: Uuid,
    kind: String,
    package_id: Option<Uuid>,
    attempt_id: Uuid,
    delivery_no: i32,
    status: String,
    payload: Value,
    available_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    row_version: i32,
}

pub(crate) async fn pending(
    pool: &PgPool,
    terminal: Uuid,
    limit: u8,
    now: DateTime<Utc>,
) -> Result<Vec<Command>, sqlx::Error> {
    type Row = (
        Uuid,
        String,
        Option<Uuid>,
        Uuid,
        i32,
        String,
        Value,
        DateTime<Utc>,
        DateTime<Utc>,
        i32,
    );
    let rows = sqlx::query_as::<_, Row>(
        "SELECT id, command_kind, package_id, attempt_id, delivery_no, status, payload,
            available_at, created_at, row_version
         FROM commands WHERE terminal_id = $1 AND status = 'pending' AND available_at <= $2
         ORDER BY available_at, created_at, id LIMIT $3",
    )
    .bind(terminal)
    .bind(now)
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                command_id,
                kind,
                package_id,
                attempt_id,
                delivery_no,
                status,
                payload,
                available_at,
                created_at,
                row_version,
            )| Command {
                command_id,
                kind,
                package_id,
                attempt_id,
                delivery_no,
                status,
                payload,
                available_at,
                created_at,
                row_version,
            },
        )
        .collect())
}

#[derive(Serialize)]
pub(crate) struct Package {
    package_id: Uuid,
    attempt_id: Uuid,
    execution_id: Uuid,
    package_hash: String,
    status: String,
    body: Value,
    canonical_body: String,
    row_version: i32,
}

pub(crate) async fn package(
    pool: &PgPool,
    terminal: Uuid,
    package_id: Uuid,
) -> Result<Package, Error> {
    let (attempt_id, execution_id, package_hash, status, body, row_version) =
        sqlx::query_as::<_, (Uuid, Uuid, String, String, Value, i32)>(
            "SELECT attempt_id, execution_id, package_hash, status, manifest, row_version
             FROM task_packages WHERE id = $1 AND terminal_id = $2",
        )
        .bind(package_id)
        .bind(terminal)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::Missing(
            "task_package_not_found",
            "Task Package not found",
        ))?;
    let canonical_body = canonical_json(&body);
    Ok(Package {
        package_id,
        attempt_id,
        execution_id,
        package_hash,
        status,
        body,
        canonical_body,
        row_version,
    })
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CancelOutcome {
    RunningCancelAccepted,
    AlreadyCompleted,
    CancelledBeforeStart,
}

impl CancelOutcome {
    fn wire(self) -> &'static str {
        match self {
            Self::RunningCancelAccepted => "running_cancel_accepted",
            Self::AlreadyCompleted => "already_completed",
            Self::CancelledBeforeStart => "cancelled_before_start",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct AcknowledgementInput {
    #[serde(default = "one")]
    pub protocol_version: u32,
    report_id: Uuid,
    outcome: CancelOutcome,
    occurred_at: DateTime<Utc>,
}

pub(super) fn one() -> u32 {
    1
}

#[derive(Serialize)]
pub(crate) struct Acknowledgement {
    report_id: Uuid,
    disposition: &'static str,
    command_status: String,
    execution_status: String,
}

impl Acknowledgement {
    fn accepted(report_id: Uuid, command_status: String, execution_status: String) -> Self {
        Self {
            report_id,
            disposition: "accepted",
            command_status,
            execution_status,
        }
    }
}

fn acknowledgement_hash(command: Uuid, outcome: CancelOutcome) -> String {
    format!(
        "{:x}",
        Sha256::digest(canonical_json(
            &json!({"command_id":command, "outcome":outcome.wire()})
        ))
    )
}

fn report_hash(payload: &Value) -> String {
    use std::fmt::Write;
    let mut ascii = String::new();
    for character in canonical_json(payload).chars() {
        if character <= '\u{7e}' {
            ascii.push(character);
        } else {
            for part in character.encode_utf16(&mut [0; 2]) {
                write!(&mut ascii, "\\u{part:04x}").expect("string formatting");
            }
        }
    }
    format!("{:x}", Sha256::digest(ascii.as_bytes()))
}

pub(crate) async fn lock_report(
    tx: &mut Transaction<'_, Postgres>,
    terminal: Uuid,
    report: Uuid,
) -> Result<(), sqlx::Error> {
    let mut hash = Sha256::new();
    hash.update(terminal.as_bytes());
    hash.update(report.as_bytes());
    let digest = hash.finalize();
    let bytes: [u8; 8] = digest[..8].try_into().expect("eight-byte report lock");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(i64::from_be_bytes(bytes))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn acknowledge(
    pool: &PgPool,
    terminal: Uuid,
    command: Uuid,
    input: AcknowledgementInput,
    correlation: Uuid,
) -> Result<Acknowledgement, Error> {
    let now = Utc::now();
    let outcome = input.outcome.wire();
    let expected_hash = acknowledgement_hash(command, input.outcome);
    let mut tx = pool.begin().await?;
    lock_report(&mut tx, terminal, input.report_id).await?;
    if let Some((existing_command, execution, existing_outcome, existing_hash)) =
        sqlx::query_as::<_, (Uuid, Uuid, String, String)>(
            "SELECT command_id, execution_id, outcome, payload_hash FROM command_acknowledgements
             WHERE terminal_id = $1 AND report_id = $2",
        )
        .bind(terminal)
        .bind(input.report_id)
        .fetch_optional(&mut *tx)
        .await?
    {
        if existing_command != command
            || existing_outcome != outcome
            || existing_hash != expected_hash
        {
            return Err(Error::Conflict(
                "command_acknowledgement_reused",
                "Acknowledgement report ID was reused with another payload",
            ));
        }
        let (command_status, execution_status) = sqlx::query_as::<_, (String, String)>(
            "SELECT c.status, e.status FROM commands c CROSS JOIN executions e WHERE c.id = $1 AND e.id = $2",
        ).bind(command).bind(execution).fetch_optional(&mut *tx).await?
            .ok_or(Error::Conflict("command_acknowledgement_incomplete", "Acknowledgement state is incomplete"))?;
        tx.commit().await?;
        return Ok(Acknowledgement::accepted(
            input.report_id,
            command_status,
            execution_status,
        ));
    }

    let attempt = sqlx::query_scalar::<_, Uuid>(
        "SELECT attempt_id FROM commands WHERE id = $1 AND terminal_id = $2 AND command_kind = 'cancel_requested'",
    ).bind(command).bind(terminal).fetch_optional(&mut *tx).await?.ok_or(MISSING_COMMAND)?;
    // The scheduler also locks execution before changing attempts or commands.
    let execution = sqlx::query_as::<_, (Uuid, Uuid, String, i32, Option<DateTime<Utc>>)>(
        "SELECT e.id, e.task_request_id, e.status, e.row_version, e.cancel_requested_at FROM executions e
         JOIN execution_attempts a ON a.execution_id = e.id WHERE a.id = $1 FOR UPDATE OF e",
    ).bind(attempt).fetch_optional(&mut *tx).await?;
    let attempt_row = sqlx::query_as::<_, (String, i32)>(
        "SELECT status, row_version FROM execution_attempts WHERE id = $1 FOR UPDATE",
    )
    .bind(attempt)
    .fetch_optional(&mut *tx)
    .await?;
    let (command_status, command_version) = sqlx::query_as::<_, (String, i32)>(
        "SELECT status, row_version FROM commands WHERE id = $1 AND terminal_id = $2 AND attempt_id = $3
            AND command_kind = 'cancel_requested' FOR UPDATE",
    ).bind(command).bind(terminal).bind(attempt).fetch_optional(&mut *tx).await?.ok_or(MISSING_COMMAND)?;
    if command_status != "pending" {
        return Err(Error::Conflict(
            "command_not_pending",
            "Cancellation command is no longer pending",
        ));
    }
    let (attempt_status, attempt_version) = attempt_row.ok_or(Error::Conflict(
        "execution_attempt_missing",
        "Execution attempt is missing",
    ))?;
    let (execution, task, status, version, _) = execution
        .filter(|row| row.4.is_some())
        .ok_or(NO_EXECUTION)?;

    let execution_status = match input.outcome {
        CancelOutcome::RunningCancelAccepted | CancelOutcome::AlreadyCompleted => {
            let delayed = matches!(input.outcome, CancelOutcome::AlreadyCompleted);
            if status != "running" {
                return Err(Error::Conflict(
                    "cancel_outcome_mismatch",
                    if delayed {
                        "Terminal reported completion before its start was reconciled"
                    } else {
                        "Terminal reported running for a non-running task"
                    },
                ));
            }
            let changed = sqlx::query(
                "UPDATE executions SET cancel_deadline_at = $3, cancel_delivery_delayed = $4,
                    cancel_delivery_note = $5, row_version = row_version + 1
                 WHERE id = $1 AND row_version = $2 AND cancel_requested_at IS NOT NULL",
            )
            .bind(execution)
            .bind(version)
            .bind((!delayed).then_some(now + TimeDelta::seconds(60)))
            .bind(delayed)
            .bind(delayed.then_some("取消请求未能及时送达"))
            .execute(&mut *tx)
            .await?;
            if changed.rows_affected() != 1 {
                return Err(CHANGED_EXECUTION);
            }
            status
        }
        CancelOutcome::CancelledBeforeStart => {
            if status != "queued" || attempt_status != "queued" {
                return Err(Error::Conflict(
                    "cancel_outcome_mismatch",
                    "Terminal reported not started for an active execution",
                ));
            }
            revoke_delivery(&mut tx, attempt, now).await?;
            let changed = sqlx::query(
                "UPDATE execution_attempts SET status = 'cancelled', result = NULL, ended_at = $3,
                   error_code = NULL, retryable = false, failure_phase = NULL, row_version = row_version + 1
                 WHERE id = $1 AND row_version = $2 AND status = 'queued'",
            ).bind(attempt).bind(attempt_version).bind(now).execute(&mut *tx).await?;
            if changed.rows_affected() != 1 {
                return Err(CHANGED_EXECUTION);
            }
            let changed = sqlx::query(
                "UPDATE executions SET status = 'cancelled', result = NULL, ended_at = $3, row_version = row_version + 1
                 WHERE id = $1 AND row_version = $2 AND status = 'queued'",
            ).bind(execution).bind(version).bind(now).execute(&mut *tx).await?;
            if changed.rows_affected() != 1 {
                return Err(CHANGED_EXECUTION);
            }
            settle_task(&mut tx, task, true, correlation, now).await?;
            for (kind, id) in [("execution_attempt", attempt), ("execution", execution)] {
                sqlx::query(
                    "INSERT INTO state_transitions (id,aggregate_type,aggregate_id,from_status,to_status,
                       actor_type,reason_code,correlation_id,occurred_at)
                     VALUES (gen_random_uuid(),$1,$2,'queued','cancelled','terminal',$1||'_cancelled',$3,$4)",
                ).bind(kind).bind(id).bind(correlation).bind(now).execute(&mut *tx).await?;
            }
            "cancelled".to_owned()
        }
    };

    let changed = sqlx::query(
        "UPDATE commands SET status = 'acknowledged', acknowledged_at = $3, row_version = row_version + 1
         WHERE id = $1 AND row_version = $2 AND status = 'pending'",
    ).bind(command).bind(command_version).bind(now).execute(&mut *tx).await?;
    if changed.rows_affected() != 1 {
        return Err(Error::Conflict(
            "command_acknowledgement_conflict",
            "Command changed",
        ));
    }
    sqlx::query(
        "INSERT INTO command_acknowledgements (terminal_id,report_id,command_id,attempt_id,
            execution_id,outcome,payload_hash,occurred_at,received_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(terminal)
    .bind(input.report_id)
    .bind(command)
    .bind(attempt)
    .bind(execution)
    .bind(outcome)
    .bind(expected_hash)
    .bind(input.occurred_at)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    record_event(
        &mut tx,
        (
            "execution.cancel_command_acknowledged.v1",
            "execution",
            execution,
        ),
        correlation,
        now,
        outcome,
        json!({"terminal_id":terminal,"command_id":command,"attempt_id":attempt,"outcome":outcome}),
    )
    .await?;
    tx.commit().await?;
    Ok(Acknowledgement::accepted(
        input.report_id,
        "acknowledged".to_owned(),
        execution_status,
    ))
}

async fn revoke_delivery(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let missing = || {
        Error::Conflict(
            "execution_delivery_missing",
            "Cancellation delivery is incomplete",
        )
    };
    let (package, version) = sqlx::query_as::<_, (Uuid, i32)>(
        "SELECT id, row_version FROM task_packages WHERE attempt_id = $1 FOR UPDATE",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(missing)?;
    let (permit, permit_version, state) = sqlx::query_as::<_, (Uuid, i32, String)>(
        "SELECT id, row_version, status FROM offline_start_permits WHERE attempt_id = $1 FOR UPDATE",
    ).bind(attempt).fetch_optional(&mut **tx).await?.ok_or_else(missing)?;
    if state != "issued" {
        return Err(Error::Conflict(
            "offline_permit_not_revocable",
            "Offline permit was already used",
        ));
    }
    let changed = sqlx::query(
        "UPDATE task_packages SET status = 'cancelled', failed_at = $3, row_version = row_version + 1
         WHERE id = $1 AND row_version = $2 AND status = 'accepted'",
    ).bind(package).bind(version).bind(now).execute(&mut **tx).await?;
    if changed.rows_affected() != 1 {
        return Err(CHANGED_DELIVERY);
    }
    let changed = sqlx::query(
        "UPDATE offline_start_permits SET status = 'revoked', revoked_at = $3, row_version = row_version + 1
         WHERE id = $1 AND row_version = $2 AND status = 'issued'",
    ).bind(permit).bind(permit_version).bind(now).execute(&mut **tx).await?;
    if changed.rows_affected() != 1 {
        return Err(CHANGED_DELIVERY);
    }
    Ok(())
}

async fn record_event(
    tx: &mut Transaction<'_, Postgres>,
    event: (&str, &str, Uuid),
    correlation: Uuid,
    now: DateTime<Utc>,
    reason: &str,
    payload: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH event AS (
           INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,
               correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
           VALUES (gen_random_uuid(),$1,1,$2,$3,$4,$5,$6,'pending',0,$5,1,'maa')
         )
         INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
         VALUES (gen_random_uuid(),'terminal',$7,$2,$3,$4,
             $6::jsonb || jsonb_build_object('reason_code',$8::text),$8,'maa')",
    ).bind(event.0).bind(event.1).bind(event.2).bind(correlation).bind(now).bind(payload)
        .bind(event.0.strip_suffix(".v1").unwrap_or(event.0)).bind(reason).execute(&mut **tx).await?;
    Ok(())
}

async fn terminal_transition(
    tx: &mut Transaction<'_, Postgres>,
    aggregate: (&str, Uuid),
    states: (&str, &str),
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO state_transitions (id,aggregate_type,aggregate_id,from_status,to_status,
           actor_type,reason_code,correlation_id,occurred_at)
         VALUES (gen_random_uuid(),$1,$2,$3,$4,'terminal',$1||'_'||$4,$5,$6)",
    )
    .bind(aggregate.0)
    .bind(aggregate.1)
    .bind(states.0)
    .bind(states.1)
    .bind(correlation)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
