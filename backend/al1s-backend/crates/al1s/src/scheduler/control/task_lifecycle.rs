use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    Error, Store, TASK_MISSING,
    writes::{self, Change},
};

pub(super) const STALE_TASK: Error =
    Error::Conflict("stale_task_version", "Task changed concurrently");
const TERMINAL_TASK: Error = Error::Conflict(
    "task_not_cancellable",
    "Task is already in a terminal state",
);
const CANCEL_CONFLICT: Error = Error::Conflict(
    "execution_cancel_conflict",
    "Execution changed concurrently",
);

struct Execution {
    id: Uuid,
    terminal: Uuid,
    status: String,
    version: i32,
    cancel_requested_at: Option<DateTime<Utc>>,
}

impl Store {
    pub(crate) async fn cancel_task(
        &self,
        id: Uuid,
        version: i32,
        correlation: Uuid,
    ) -> Result<Value, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let (kind, state, current) = locked_task(&mut tx, id).await?;
        if current != version {
            return Err(STALE_TASK);
        }
        if !matches!(kind.as_str(), "single" | "batch") {
            return Err(Error::Conflict(
                "task_cancel_requires_single",
                "Loop and timed tasks must be terminated through their schedule",
            ));
        }
        if state != "active" {
            return Err(TERMINAL_TASK);
        }
        let mut execution = sqlx::query_as::<_, (Uuid, Uuid, String, i32, Option<DateTime<Utc>>)>(
            "SELECT id,terminal_id,status,row_version,cancel_requested_at FROM executions
             WHERE task_request_id=$1 ORDER BY created_at DESC,id DESC LIMIT 1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .map(
            |(id, terminal, status, version, cancel_requested_at)| Execution {
                id,
                terminal,
                status,
                version,
                cancel_requested_at,
            },
        );
        if kind == "batch" {
            cancel_planned(&mut tx, id, now).await?;
            if execution
                .as_ref()
                .is_some_and(|e| matches!(e.status.as_str(), "ended" | "cancelled" | "timed_out"))
            {
                execution = None;
            }
        }
        if let Some(execution) = &execution {
            let state = execution.status.as_str();
            if !matches!(state, "waiting" | "queued" | "running") {
                return Err(Error::Conflict(
                    "task_not_cancellable",
                    "Single task is already in a terminal state",
                ));
            }
            let attempt = sqlx::query_as::<_, (Uuid, String, i32)>(
                "SELECT id,status,row_version FROM execution_attempts
                 WHERE execution_id=$1 AND status IN ('queued','running') FOR UPDATE",
            )
            .bind(execution.id)
            .fetch_optional(&mut *tx)
            .await?;
            let live = if let Some((attempt, _, _)) = attempt.as_ref().filter(|_| state == "queued")
            {
                sqlx::query_scalar::<_,Uuid>(
                    "SELECT id FROM offline_start_permits WHERE attempt_id=$1 AND status='issued' AND expires_at>$2 FOR UPDATE",
                ).bind(attempt).bind(now).fetch_optional(&mut *tx).await?.is_some()
            } else {
                false
            };
            if state == "running" || live {
                if execution.cancel_requested_at.is_none() {
                    request_terminal_cancel(
                        &mut tx,
                        id,
                        execution,
                        attempt.map(|item| item.0),
                        correlation,
                        now,
                    )
                    .await?;
                }
                tx.commit().await?;
                return Ok(cancellation(
                    id,
                    "active",
                    Some(execution.id),
                    Some(state),
                    true,
                    version,
                ));
            }
            let mut changes = Vec::new();
            if let Some((attempt, status, version)) = attempt.as_ref() {
                let changed = sqlx::query(
                    "UPDATE execution_attempts SET status='cancelled',result=NULL,ended_at=$3,
                       error_code=NULL,retryable=NULL,failure_phase=NULL,row_version=row_version+1
                     WHERE id=$1 AND row_version=$2 AND status IN ('queued','running')",
                )
                .bind(attempt)
                .bind(version)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                if changed.rows_affected() != 1 {
                    return Err(Error::Conflict(
                        "attempt_cancel_conflict",
                        "Attempt changed concurrently",
                    ));
                }
                changes.push(cancel_change(
                    "execution_attempt",
                    *attempt,
                    status,
                    "task_cancelled",
                ));
            }
            let changed=sqlx::query(
                "UPDATE executions SET status='cancelled',result=NULL,ended_at=$3,row_version=row_version+1
                 WHERE id=$1 AND row_version=$2 AND status IN ('waiting','queued')",
            ).bind(execution.id).bind(execution.version).bind(now).execute(&mut *tx).await?;
            if changed.rows_affected() != 1 {
                return Err(CANCEL_CONFLICT);
            }
            changes.push(cancel_change(
                "execution",
                execution.id,
                state,
                "task_cancelled",
            ));
            writes::transitions(&mut tx, &changes, correlation, now).await?;
        }
        let planned = cancel_planned(&mut tx, id, now).await?;
        let mut changes: Vec<_> = planned
            .into_iter()
            .map(|item| cancel_change("plan_occurrence", item, "planned", "task_cancelled"))
            .collect();
        let version = set_task_lifecycle(&mut tx, id, version, "cancelled", now)
            .await?
            .ok_or(Error::Conflict(
                "task_state_conflict",
                "Task changed concurrently",
            ))?;
        changes.push(cancel_change(
            "task_request",
            id,
            "active",
            "task_cancelled",
        ));
        writes::transitions(&mut tx, &changes, correlation, now).await?;
        let execution_id = execution.map(|e| e.id);
        writes::record(
            &mut tx,
            (
                "execution.task_cancelled.v1",
                "execution.task.cancel",
                "task_cancelled",
            ),
            ("task_request", id),
            correlation,
            now,
            json!({"task_id":id,"execution_id":execution_id}),
        )
        .await?;
        tx.commit().await?;
        Ok(cancellation(
            id,
            "cancelled",
            execution_id,
            execution_id.map(|_| "cancelled"),
            false,
            version,
        ))
    }

    pub(crate) async fn delete_history(
        &self,
        id: Uuid,
        version: i32,
        correlation: Uuid,
    ) -> Result<(), Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let (_, state, current) = locked_task(&mut tx, id).await?;
        if current != version {
            return Err(STALE_TASK);
        }
        if state == "active" {
            return Err(Error::Conflict(
                "active_task_delete_forbidden",
                "Active tasks must be cancelled or terminated before deleting history",
            ));
        }
        let changed = sqlx::query(
            "UPDATE task_requests SET deleted_at=$3,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL",
        )
        .bind(id)
        .bind(version)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(STALE_TASK);
        }
        writes::record(
            &mut tx,
            (
                "execution.task_history_deleted.v1",
                "execution.task.history_delete",
                "task_history_deleted",
            ),
            ("task_request", id),
            correlation,
            now,
            json!({"task_id":id}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

fn cancellation(
    id: Uuid,
    lifecycle: &str,
    execution: Option<Uuid>,
    status: Option<&str>,
    pending: bool,
    version: i32,
) -> Value {
    json!({"task_id":id,"lifecycle_status":lifecycle,"execution_id":execution,
          "execution_status":status,"pending_terminal_ack":pending,"row_version":version})
}

fn cancel_change<'a>(kind: &'a str, id: Uuid, status: &'a str, reason: &'a str) -> Change<'a> {
    Change {
        aggregate_type: kind,
        aggregate_id: id,
        from_status: Some(status),
        to_status: "cancelled",
        reason_code: reason,
    }
}

async fn cancel_planned(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE plan_occurrences SET status='cancelled',settled_at=$2,materialization_owner=NULL,
             materialization_expires_at=NULL,row_version=row_version+1
         WHERE task_request_id=$1 AND status='planned' RETURNING id",
    )
    .bind(id)
    .bind(now)
    .fetch_all(&mut **tx)
    .await
}

pub(super) async fn locked_task(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(String, String, i32), Error> {
    sqlx::query_as(
        "SELECT task_type,lifecycle_status,row_version FROM task_requests
         WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(TASK_MISSING)
}

pub(super) async fn set_task_lifecycle(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    version: i32,
    status: &str,
    now: DateTime<Utc>,
) -> Result<Option<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE task_requests SET lifecycle_status=$3,completed_at=$4,row_version=row_version+1
         WHERE id=$1 AND row_version=$2 RETURNING row_version",
    )
    .bind(id)
    .bind(version)
    .bind(status)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
}

async fn request_terminal_cancel(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    execution: &Execution,
    attempt: Option<Uuid>,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let changed=sqlx::query(
        "UPDATE executions SET cancel_requested_at=$3,cancel_reason='operator',cancel_deadline_at=NULL,
             row_version=row_version+1 WHERE id=$1 AND row_version=$2
             AND status IN ('queued','running') AND cancel_requested_at IS NULL",
    ).bind(execution.id).bind(execution.version).bind(now).execute(&mut **tx).await?;
    if changed.rows_affected() != 1 {
        return Err(CANCEL_CONFLICT);
    }
    let attempt = attempt.ok_or(Error::Conflict(
        "execution_attempt_missing",
        "Active execution attempt is missing",
    ))?;
    let (package, protocol) = sqlx::query_as::<_, (Uuid, i32)>(
        "SELECT id,protocol_version FROM task_packages WHERE attempt_id=$1 FOR UPDATE",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Conflict(
        "task_package_missing",
        "Active task package is missing",
    ))?;
    let command = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO commands (id,terminal_id,command_kind,package_id,attempt_id,delivery_no,status,payload,
            available_at,created_at,row_version)
         VALUES ($1,$2,'cancel_requested',$3,$4,1,'pending',
           jsonb_build_object('protocol_version',$5::int,'reason','operator','cleanup_grace_seconds',60),$6,$6,1)",
    ).bind(command).bind(execution.terminal).bind(package).bind(attempt).bind(protocol).bind(now)
        .execute(&mut **tx).await?;
    writes::record(
        tx,
        (
            "execution.cancel_requested.v1",
            "execution.task.cancel",
            "execution_cancel_requested",
        ),
        ("task_request", task),
        correlation,
        now,
        json!({"task_id":task,"terminal_id":execution.terminal,
          "execution_id":execution.id,"attempt_id":attempt,"command_id":command}),
    )
    .await?;
    Ok(())
}
