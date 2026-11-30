pub(crate) mod control;
mod definitions;
mod materialize;

#[cfg(test)]
pub(crate) use definitions::lock_task_content;
pub(crate) use definitions::{candidate_recovery, quick_candidate};

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::{PgPool, Postgres, Row, Transaction};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::retained_logs::{Level, LocalLog};

pub(crate) async fn run(
    pool: PgPool,
    interval: Duration,
    mut ready: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
    logs: mpsc::Sender<LocalLog>,
) {
    let started = tokio::select! {
        _ = stop.changed() => false,
        result = ready.wait_for(|ready| *ready) => result.is_ok(),
    };
    if !started {
        if !*stop.borrow() {
            let _ = stop.changed().await;
        }
        return;
    }
    let worker = Uuid::new_v4();
    while !*stop.borrow() {
        let due = materialize::due(&pool, worker, &stop).await;
        if *stop.borrow() {
            break;
        }
        let outcome = async {
            let requested = request_timeouts(&pool, Utc::now()).await?;
            let finished = if *stop.borrow() {
                0
            } else {
                force_cleanup(&pool, Utc::now(), &stop).await?
            };
            Ok::<_, sqlx::Error>(due? + requested + finished)
        }
        .await;
        let event = match outcome {
            Ok(0) => None,
            Ok(_) => Some((Level::Info, "scheduler_cycle")),
            Err(_) => Some((Level::Error, "scheduler_retry")),
        };
        if let Some((level, name)) = event {
            let _ = logs.try_send(LocalLog {
                occurred_at: Utc::now(),
                level,
                message: name.to_owned(),
            });
        }
        tokio::select! {
            _ = stop.changed() => break,
            _ = tokio::time::sleep(interval) => (),
        }
    }
}

async fn request_timeouts(pool: &PgPool, now: DateTime<Utc>) -> Result<u64, sqlx::Error> {
    // State, command, outbox and audit share one PostgreSQL commit. The row
    // lock prevents a terminal's attempt receipt from racing the transition.
    let result = sqlx::query(
        "WITH due AS (
            SELECT e.id, e.row_version, e.terminal_id, a.id AS attempt_id,
                p.id AS package_id, p.protocol_version,
                gen_random_uuid() AS command_id, gen_random_uuid() AS correlation_id
            FROM executions e
            JOIN execution_attempts a ON a.execution_id = e.id AND a.status = 'running'
            JOIN task_packages p ON p.attempt_id = a.id
            WHERE e.status = 'running' AND e.timeout_at <= $1 AND e.cancel_requested_at IS NULL
            ORDER BY e.timeout_at, e.id LIMIT 50 FOR UPDATE OF e SKIP LOCKED
        ), requested AS (
            UPDATE executions e SET cancel_requested_at = $1, cancel_reason = 'timeout',
                cancel_deadline_at = $1 + INTERVAL '60 seconds', row_version = e.row_version + 1
            FROM due WHERE e.id = due.id AND e.row_version = due.row_version
            RETURNING due.id, due.terminal_id, due.attempt_id, due.package_id,
               due.protocol_version, due.command_id, due.correlation_id
        ), published AS (
            INSERT INTO commands (
                id, terminal_id, command_kind, package_id, attempt_id, delivery_no, status,
                payload, available_at, created_at, row_version)
            SELECT command_id, terminal_id, 'cancel_requested', package_id, attempt_id, 1, 'pending',
              jsonb_build_object('protocol_version', protocol_version, 'reason', 'timeout',
                'cleanup_grace_seconds', 60), $1, $1, 1
            FROM requested RETURNING id
        ), outbox AS (
            INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,
                correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
            SELECT gen_random_uuid(), 'execution.cancel_requested.v1', 1, 'execution', r.id,
              r.correlation_id, $1, jsonb_build_object('terminal_id',r.terminal_id,'execution_id',r.id,
                'attempt_id',r.attempt_id,'command_id',r.command_id,'reason','execution_timeout'),
              'pending',0,$1,1,'maa'
            FROM requested r JOIN published p ON p.id = r.command_id
        )
        INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
        SELECT gen_random_uuid(), 'system', 'execution.cancel_requested', 'execution', r.id, r.correlation_id,
          jsonb_build_object('terminal_id',r.terminal_id,'execution_id',r.id,'attempt_id',r.attempt_id,
            'command_id',r.command_id,'reason','execution_timeout','reason_code','execution_timeout'),
          'execution_timeout','maa'
        FROM requested r JOIN published p ON p.id = r.command_id",
    ).bind(now).execute(pool).await?;
    Ok(result.rows_affected())
}

struct Cleanup {
    execution: Uuid,
    execution_version: i32,
    attempt: Uuid,
    attempt_version: i32,
    task: Uuid,
    terminal: Uuid,
    operator: bool,
    lease: Option<Uuid>,
    lease_version: Option<i32>,
}

async fn force_cleanup(
    pool: &PgPool,
    now: DateTime<Utc>,
    stop: &watch::Receiver<bool>,
) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let rows = sqlx::query(
        "SELECT e.id AS execution, e.row_version AS execution_version,
            a.id AS attempt, a.row_version AS attempt_version, e.task_request_id AS task,
            e.terminal_id AS terminal, e.cancel_reason = 'operator' AS operator,
            l.id AS lease, l.row_version AS lease_version
         FROM executions e JOIN execution_attempts a ON a.execution_id = e.id AND a.status = 'running'
           LEFT JOIN execution_leases l ON l.id = a.lease_id AND l.owner_kind = 'execution_attempt'
               AND l.owner_id = a.id AND l.released_at IS NULL
         WHERE e.status = 'running' AND e.cancel_deadline_at <= $1
         ORDER BY e.cancel_deadline_at, e.id LIMIT 50 FOR UPDATE OF e SKIP LOCKED",
    ).bind(now).fetch_all(&mut *tx).await?;
    let mut count = 0;
    for row in rows {
        if *stop.borrow() {
            break;
        }
        let claim = Cleanup {
            execution: row.try_get("execution")?,
            execution_version: row.try_get("execution_version")?,
            attempt: row.try_get("attempt")?,
            attempt_version: row.try_get("attempt_version")?,
            task: row.try_get("task")?,
            terminal: row.try_get("terminal")?,
            operator: row.try_get("operator")?,
            lease: row.try_get("lease")?,
            lease_version: row.try_get("lease_version")?,
        };
        cleanup_execution(&mut tx, &claim, now).await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

async fn cleanup_execution(
    tx: &mut Transaction<'_, Postgres>,
    claim: &Cleanup,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let (status, error_code) = if claim.operator {
        ("cancelled", "CANCEL_CLEANUP_DEADLINE_EXCEEDED")
    } else {
        ("timed_out", "TIMEOUT_CLEANUP_DEADLINE_EXCEEDED")
    };
    let correlation = Uuid::new_v4();
    let updated = sqlx::query(
        "UPDATE execution_attempts SET status = $3, result = NULL, ended_at = $4,
            error_code = $5, retryable = false, failure_phase = 'cleanup', row_version = row_version + 1
         WHERE id = $1 AND row_version = $2 AND status = 'running'",
    ).bind(claim.attempt).bind(claim.attempt_version).bind(status).bind(now).bind(error_code)
        .execute(&mut **tx).await?;
    if updated.rows_affected() != 1 {
        return Err(concurrent());
    }
    let updated = sqlx::query(
        "UPDATE executions SET status = $3, result = NULL, ended_at = $4, row_version = row_version + 1
         WHERE id = $1 AND row_version = $2 AND status = 'running'",
    ).bind(claim.execution).bind(claim.execution_version).bind(status).bind(now).execute(&mut **tx).await?;
    if updated.rows_affected() != 1 {
        return Err(concurrent());
    }
    if let (Some(lease), Some(version)) = (claim.lease, claim.lease_version) {
        sqlx::query(
            "UPDATE execution_leases SET released_at = $4, row_version = row_version + 1
            WHERE id = $1 AND row_version = $2 AND owner_kind = 'execution_attempt'
                AND owner_id = $3 AND released_at IS NULL",
        )
        .bind(lease)
        .bind(version)
        .bind(claim.attempt)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query("UPDATE commands SET status = 'superseded', acknowledged_at = $2, row_version = row_version + 1
        WHERE attempt_id = $1 AND status = 'pending'").bind(claim.attempt).bind(now).execute(&mut **tx).await?;
    settle_task(tx, claim.task, claim.operator, correlation, now).await?;
    for (kind, id) in [
        ("execution_attempt", claim.attempt),
        ("execution", claim.execution),
    ] {
        transition(
            tx,
            kind,
            id,
            "running",
            status,
            "cleanup_deadline_exceeded",
            correlation,
            now,
        )
        .await?;
    }
    let event = format!("execution.{status}");
    let body = json!({"terminal_id": claim.terminal, "execution_id": claim.execution,
        "attempt_id": claim.attempt, "command_id": null, "reason": "cleanup_deadline_exceeded"});
    sqlx::query("WITH outbox AS (
        INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,
          correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
        VALUES (gen_random_uuid(),$1||'.v1',1,'execution',$2,$3,$4,$5,'pending',0,$4,1,'maa')
      )
      INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
      VALUES (gen_random_uuid(),'system',$1,'execution',$2,$3,$5::jsonb || $6::jsonb,'cleanup_deadline_exceeded','maa')")
        .bind(event).bind(claim.execution).bind(correlation).bind(now).bind(body)
        .bind(json!({"reason_code": "cleanup_deadline_exceeded"})).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn settle_task(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    operator: bool,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let schedule = sqlx::query_as::<_, (Uuid, String, i32)>(
        "SELECT id, status, row_version FROM task_schedules WHERE task_request_id = $1 FOR UPDATE",
    )
    .bind(task)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some((id, _, _)) = &schedule {
        if unsettled(tx, Some(*id), task).await? {
            return Ok(());
        }
    }
    let (kind, state, version) = sqlx::query_as::<_, (String, String, i32)>(
        "SELECT task_type, lifecycle_status, row_version FROM task_requests WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    ).bind(task).fetch_one(&mut **tx).await?;
    if kind == "batch" && unsettled(tx, None, task).await? {
        return Ok(());
    }
    let mut target = if operator { "cancelled" } else { "completed" };
    if let Some((id, status, version)) = schedule {
        target = match status.as_str() {
            "active" | "paused" => "completed",
            "terminating" => "terminated",
            _ => return Err(concurrent()),
        };
        let changed = sqlx::query("UPDATE task_schedules SET status = $3, paused_at = NULL,
            completed_at = $4, updated_at = $4, row_version = row_version + 1 WHERE id = $1 AND row_version = $2")
            .bind(id).bind(version).bind(target).bind(now).execute(&mut **tx).await?;
        if changed.rows_affected() != 1 {
            return Err(concurrent());
        }
        transition(
            tx,
            "task_schedule",
            id,
            &status,
            target,
            "schedule_settled",
            correlation,
            now,
        )
        .await?;
    }
    let changed = sqlx::query(
        "UPDATE task_requests SET lifecycle_status = $3, completed_at = $4,
        row_version = row_version + 1 WHERE id = $1 AND row_version = $2",
    )
    .bind(task)
    .bind(version)
    .bind(target)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(concurrent());
    }
    transition(
        tx,
        "task_request",
        task,
        &state,
        target,
        "task_settled",
        correlation,
        now,
    )
    .await
}

async fn unsettled(
    tx: &mut Transaction<'_, Postgres>,
    schedule: Option<Uuid>,
    task: Uuid,
) -> Result<bool, sqlx::Error> {
    let query = if schedule.is_some() {
        "SELECT EXISTS (SELECT 1 FROM plan_occurrences p LEFT JOIN executions e ON e.occurrence_id = p.id
           WHERE p.schedule_id = $1 AND (p.status = 'planned' OR e.status IN ('waiting','queued','running')))"
    } else {
        "SELECT EXISTS (SELECT 1 FROM plan_occurrences p LEFT JOIN executions e ON e.occurrence_id = p.id
           WHERE p.task_request_id = $1 AND (p.status = 'planned' OR e.status IN ('waiting','queued','running')))"
    };
    sqlx::query_scalar::<_, bool>(query)
        .bind(schedule.unwrap_or(task))
        .fetch_one(&mut **tx)
        .await
}

async fn transition(
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    id: Uuid,
    from: &str,
    to: &str,
    reason: &str,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO state_transitions (id, aggregate_type, aggregate_id, from_status,
        to_status, actor_type, reason_code, correlation_id, occurred_at)
        VALUES (gen_random_uuid(), $1, $2, $3, $4, 'system', $5, $6, $7)",
    )
    .bind(kind)
    .bind(id)
    .bind(from)
    .bind(to)
    .bind(reason)
    .bind(correlation)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn concurrent() -> sqlx::Error {
    sqlx::Error::Protocol("execution cleanup changed concurrently".to_owned())
}
