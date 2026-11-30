use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use super::{
    Error, SCHEDULE_MISSING, Store,
    creation::{DailyTime, MAX_OCCURRENCES, Timed, add_occurrences, save_revision},
    task_lifecycle::{locked_task, set_task_lifecycle},
    writes::{self, Change},
};

const STALE: Error = Error::Conflict(
    "stale_schedule_version",
    "Task schedule changed concurrently",
);
const COUNT: Error = Error::Invalid(
    "invalid_timed_occurrence_count",
    "Timed task must contain between 1 and 10000 occurrences",
);

#[derive(Clone, Copy)]
pub(crate) enum ScheduleAction {
    Pause,
    Resume,
    Terminate,
}

impl ScheduleAction {
    fn requested(self) -> &'static str {
        match self {
            Self::Pause => "paused",
            Self::Resume => "active",
            Self::Terminate => "terminating",
        }
    }
    fn allowed(self, state: &str) -> bool {
        matches!(
            (self, state),
            (Self::Pause, "active")
                | (Self::Resume, "paused")
                | (Self::Terminate, "active" | "paused")
        )
    }
}

struct Schedule {
    id: Uuid,
    task: Uuid,
    status: String,
    kind: String,
    version: i32,
    revision: Option<i32>,
}

async fn schedule_lock(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Schedule, Error> {
    let row = sqlx::query(
        "SELECT task_request_id,status,schedule_type,row_version,current_revision
           FROM task_schedules WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(SCHEDULE_MISSING)?;
    Ok(Schedule {
        id,
        task: row.try_get("task_request_id")?,
        status: row.try_get("status")?,
        kind: row.try_get("schedule_type")?,
        version: row.try_get("row_version")?,
        revision: row.try_get("current_revision")?,
    })
}

async fn view(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('schedule_id',id,'task_request_id',task_request_id,'schedule_type',schedule_type,
          'status',status,'total_occurrences',total_occurrences,'current_revision',current_revision,
          'row_version',row_version,'paused_at',paused_at,'completed_at',completed_at)
          FROM task_schedules WHERE id=$1",
    ).bind(id).fetch_one(&mut **tx).await
}

struct Outcome {
    status: &'static str,
    event: &'static str,
    schedule_reason: &'static str,
    occurrence_status: &'static str,
    occurrence_reason: &'static str,
    occurrences: Vec<Uuid>,
    executions: Vec<Uuid>,
    attempts: Vec<Uuid>,
}

impl Store {
    pub(crate) async fn change_schedule(
        &self,
        id: Uuid,
        expected: i32,
        action: ScheduleAction,
        correlation: Uuid,
    ) -> Result<Value, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let schedule = schedule_lock(&mut tx, id).await?;
        if !action.allowed(&schedule.status) {
            return Err(Error::ConflictDetail(
                "invalid_task_schedule_transition",
                format!(
                    "Cannot transition task_schedule from {} to {}",
                    schedule.status,
                    action.requested()
                ),
            ));
        }
        if schedule.version != expected {
            return Err(STALE);
        }
        let result = match action {
            ScheduleAction::Pause | ScheduleAction::Resume => {
                pause_or_resume(&mut tx, &schedule, action, now).await?
            }
            ScheduleAction::Terminate => terminate(&mut tx, id, now).await?,
        };
        let done = matches!(result.status, "completed" | "terminated");
        let changed=sqlx::query(
            "UPDATE task_schedules SET status=$3,updated_at=$4,paused_at=CASE WHEN $3='paused' THEN $4 END,
                completed_at=CASE WHEN $5 THEN $4 END,row_version=row_version+1
             WHERE id=$1 AND row_version=$2",
        ).bind(id).bind(expected).bind(result.status).bind(now).bind(done).execute(&mut *tx).await?;
        if changed.rows_affected() != 1 {
            return Err(STALE);
        }
        let mut changes = vec![change(
            "task_schedule",
            id,
            Some(&schedule.status),
            result.status,
            result.schedule_reason,
        )];
        changes.extend(result.occurrences.iter().map(|id| {
            change(
                "plan_occurrence",
                *id,
                Some("planned"),
                result.occurrence_status,
                result.occurrence_reason,
            )
        }));
        changes.extend(result.executions.iter().map(|id| {
            change(
                "execution",
                *id,
                Some("queued"),
                "cancelled",
                "schedule_terminated",
            )
        }));
        changes.extend(result.attempts.iter().map(|id| {
            change(
                "execution_attempt",
                *id,
                Some("queued"),
                "cancelled",
                "schedule_terminated",
            )
        }));
        let previous;
        if done {
            let (_, prior, version) = locked_task(&mut tx, schedule.task).await?;
            previous = prior;
            let cancelled = result.status == "terminated";
            if set_task_lifecycle(&mut tx, schedule.task, version, result.status, now)
                .await?
                .is_none()
            {
                return Err(if cancelled {
                    Error::Conflict("task_state_conflict", "Task state changed concurrently")
                } else {
                    Error::Conflict(
                        "task_completion_conflict",
                        "Task state changed concurrently",
                    )
                });
            }
            let reason = if cancelled {
                "schedule_terminated"
            } else {
                result.schedule_reason
            };
            changes.push(change(
                "task_request",
                schedule.task,
                Some(&previous),
                result.status,
                reason,
            ));
        }
        writes::transitions(&mut tx, &changes, correlation, now).await?;
        let event = format!("execution.schedule_{}.v1", result.event);
        let audit = format!("execution.schedule.{}", result.event);
        let reason = format!("schedule_{}", result.event);
        writes::record(
            &mut tx,
            (&event, &audit, &reason),
            ("task_schedule", id),
            correlation,
            now,
            json!({"schedule_id":id,"task_id":schedule.task,"status":result.status,
                   "affected_occurrences":result.occurrences.len()}),
        )
        .await?;
        let value = view(&mut tx, id).await?;
        tx.commit().await?;
        Ok(value)
    }

    pub(crate) async fn revise(
        &self,
        id: Uuid,
        input: Revision,
        correlation: Uuid,
    ) -> Result<Value, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let schedule = schedule_lock(&mut tx, id).await?;
        if schedule.version != input.expected_version {
            return Err(STALE);
        }
        if schedule.kind != "timed" {
            return Err(Error::Conflict(
                "schedule_revision_requires_timed",
                "Only timed schedules can be revised",
            ));
        }
        if !matches!(schedule.status.as_str(), "active" | "paused") {
            return Err(Error::Conflict(
                "schedule_not_revisable",
                "Only active or paused schedules can be revised",
            ));
        }
        let (current, zone, old_start, old_end, number) =
            sqlx::query_as::<_, (Uuid, String, NaiveDate, NaiveDate, i32)>(
                "SELECT id,timezone,start_date,end_date,revision FROM task_schedule_revisions
             WHERE schedule_id=$1 AND revision=$2",
            )
            .bind(id)
            .bind(schedule.revision)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Conflict(
                "schedule_revision_missing",
                "Timed schedule current revision is missing",
            ))?;
        let previous=sqlx::query_scalar::<_,NaiveTime>(
            "SELECT local_time FROM task_schedule_revision_times WHERE schedule_revision_id=$1 ORDER BY ordinal",
        ).bind(current).fetch_all(&mut *tx).await?;
        let timed = Timed {
            timezone: zone,
            start_date: input.start_date,
            end_date: input.end_date,
            daily_times: input.daily_times,
        };
        let desired = timed.instants("Timed task must contain between 1 and 10000 occurrences")?;
        if timed.start_date == old_start
            && timed.end_date == old_end
            && timed.local_times() == previous
        {
            let value = revision_reply(view(&mut tx, id).await?, number, false, 0, 0, 0);
            tx.commit().await?;
            return Ok(value);
        }
        let rows = sqlx::query_as::<_, (Uuid, String, DateTime<Utc>)>(
            "SELECT id,status,scheduled_for FROM plan_occurrences
             WHERE schedule_id=$1 AND scheduled_for>$2 AND status IN ('planned','materialized')
             ORDER BY ordinal FOR UPDATE",
        )
        .bind(id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        let (last,total,any_materialized)=sqlx::query_as::<_,(i32,i64,bool)>(
            "SELECT coalesce(max(ordinal),0),count(*) FILTER(WHERE status<>'cancelled'),
                coalesce(bool_or(status='materialized'),false) FROM plan_occurrences WHERE schedule_id=$1",
        ).bind(id).fetch_one(&mut *tx).await?;
        if any_materialized && timed.start_date != old_start {
            return Err(Error::Conflict(
                "schedule_start_date_locked",
                "Timed schedule start date cannot change after execution has started",
            ));
        }
        let desired: BTreeSet<_> = desired
            .into_iter()
            .filter(|instant| *instant > now)
            .collect();
        let (removed, retained, added) = reconcile(rows, desired)?;
        let after = total - (removed.len() as i64) + (added.len() as i64);
        if !(1..=MAX_OCCURRENCES as i64).contains(&after) {
            return Err(COUNT);
        }
        let number = number + 1;
        let revision = save_revision(&mut tx, id, number, &timed, now).await?;
        let cancelled=sqlx::query_scalar::<_,Uuid>(
            "UPDATE plan_occurrences SET status='cancelled',settled_at=$2,materialization_owner=NULL,
                materialization_expires_at=NULL,row_version=row_version+1
             WHERE id=ANY($1) AND status='planned' RETURNING id",
        ).bind(&removed).bind(now).fetch_all(&mut *tx).await?;
        if cancelled.len() != removed.len() {
            return Err(Error::Conflict(
                "schedule_occurrence_conflict",
                "A future occurrence changed concurrently",
            ));
        }
        let added = add_occurrences(
            &mut tx,
            schedule.task,
            Some(id),
            Some(revision),
            last + 1,
            &added,
            now,
        )
        .await?;
        let updated = sqlx::query(
            "UPDATE task_schedules SET total_occurrences=$3,start_date=$4,end_date=$5,
              current_revision=$6,updated_at=$7,row_version=row_version+1
             WHERE id=$1 AND row_version=$2",
        )
        .bind(id)
        .bind(input.expected_version)
        .bind(after as i32)
        .bind(timed.start_date)
        .bind(timed.end_date)
        .bind(number)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(STALE);
        }
        let reason = "schedule_definition_revised";
        let mut changes: Vec<_> = cancelled
            .iter()
            .map(|id| change("plan_occurrence", *id, Some("planned"), "cancelled", reason))
            .collect();
        changes.extend(
            added
                .iter()
                .map(|id| change("plan_occurrence", *id, None, "planned", reason)),
        );
        changes.push(change(
            "task_schedule",
            id,
            Some(&schedule.status),
            &schedule.status,
            reason,
        ));
        writes::transitions(&mut tx, &changes, correlation, now).await?;
        writes::record(&mut tx,("execution.schedule_revised.v1","execution.schedule.revise",reason),("task_schedule",id),
            correlation,now,json!({"schedule_id":id,"task_id":schedule.task,"revision":number,
              "retained_occurrences":retained,"cancelled_occurrences":cancelled.len(),"added_occurrences":added.len()})).await?;
        let value = revision_reply(
            view(&mut tx, id).await?,
            number,
            true,
            retained,
            cancelled.len(),
            added.len(),
        );
        tx.commit().await?;
        Ok(value)
    }
}

async fn pause_or_resume(
    tx: &mut Transaction<'_, Postgres>,
    schedule: &Schedule,
    action: ScheduleAction,
    now: DateTime<Utc>,
) -> Result<Outcome, Error> {
    let occurrences =
        if schedule.kind == "timed" {
            sqlx::query_scalar::<_,Uuid>(
            "UPDATE plan_occurrences SET status='skipped',settled_at=$2,materialization_owner=NULL,
                 materialization_expires_at=NULL,row_version=row_version+1
             WHERE schedule_id=$1 AND status='planned' AND scheduled_for<=$2 RETURNING id",
        ).bind(schedule.id).bind(now).fetch_all(&mut **tx).await?
        } else {
            Vec::new()
        };
    let (status, event, schedule_reason, occurrence_reason) =
        if matches!(action, ScheduleAction::Pause) {
            (
                "paused",
                "paused",
                "operator_paused",
                "schedule_paused_due_occurrence_skipped",
            )
        } else if super::super::unsettled(tx, Some(schedule.id), schedule.task).await? {
            (
                "active",
                "resumed",
                "operator_resumed",
                "schedule_paused_occurrence_not_replayed",
            )
        } else {
            (
                "completed",
                "completed",
                "schedule_elapsed_while_paused",
                "schedule_paused_occurrence_not_replayed",
            )
        };
    Ok(Outcome {
        status,
        event,
        schedule_reason,
        occurrence_status: "skipped",
        occurrence_reason,
        occurrences,
        executions: vec![],
        attempts: vec![],
    })
}

async fn terminate(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Outcome, Error> {
    let occurrences = sqlx::query_scalar::<_, Uuid>(
        "UPDATE plan_occurrences SET status='cancelled',settled_at=$2,materialization_owner=NULL,
             materialization_expires_at=NULL,row_version=row_version+1
         WHERE schedule_id=$1 AND status='planned' RETURNING id",
    )
    .bind(id)
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;
    let (executions,attempts)=sqlx::query_as::<_,(Vec<Uuid>,Vec<Uuid>)>(
        "WITH queued AS MATERIALIZED (
            SELECT e.id FROM executions e JOIN plan_occurrences o ON o.id=e.occurrence_id
            WHERE o.schedule_id=$1 AND e.status IN ('waiting','queued') ORDER BY e.id FOR UPDATE OF e
         ), attempts AS (
            UPDATE execution_attempts a SET status='cancelled',ended_at=$2,row_version=a.row_version+1
             WHERE a.execution_id IN (SELECT id FROM queued) AND a.status='queued' RETURNING a.id
         ), executions AS (
            UPDATE executions e SET status='cancelled',cancel_requested_at=$2,cancel_reason='operator',
               ended_at=$2,row_version=e.row_version+1 FROM queued q WHERE e.id=q.id RETURNING e.id
         )
         SELECT ARRAY(SELECT id FROM executions),ARRAY(SELECT id FROM attempts)",
    ).bind(id).bind(now).fetch_one(&mut **tx).await?;
    let running = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM executions e JOIN plan_occurrences o ON o.id=e.occurrence_id
           WHERE o.schedule_id=$1 AND e.status='running')",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    let status = if running { "terminating" } else { "terminated" };
    Ok(Outcome {
        status,
        event: status,
        schedule_reason: "operator_terminated",
        occurrence_status: "cancelled",
        occurrence_reason: "schedule_terminated",
        occurrences,
        executions,
        attempts,
    })
}

type Added = Vec<Option<DateTime<Utc>>>;

fn reconcile(
    rows: Vec<(Uuid, String, DateTime<Utc>)>,
    desired: BTreeSet<DateTime<Utc>>,
) -> Result<(Vec<Uuid>, usize, Added), Error> {
    let mut active = BTreeMap::new();
    for (id, status, instant) in rows {
        if status == "materialized" && !desired.contains(&instant) {
            return Err(Error::Conflict(
                "materialized_occurrence_immutable",
                "A materialized future occurrence cannot be removed from the schedule",
            ));
        }
        active.insert(instant, id);
    }
    let removed = active
        .iter()
        .filter(|(time, _)| !desired.contains(time))
        .map(|(_, id)| *id)
        .collect::<Vec<_>>();
    let retained = active.len() - removed.len();
    let added = desired
        .into_iter()
        .filter(|time| !active.contains_key(time))
        .map(Some)
        .collect();
    Ok((removed, retained, added))
}

fn change<'a>(
    kind: &'a str,
    id: Uuid,
    from: Option<&'a str>,
    to: &'a str,
    reason: &'a str,
) -> Change<'a> {
    Change {
        aggregate_type: kind,
        aggregate_id: id,
        from_status: from,
        to_status: to,
        reason_code: reason,
    }
}

#[derive(Deserialize)]
pub(crate) struct Revision {
    pub expected_version: i32,
    start_date: NaiveDate,
    end_date: NaiveDate,
    pub daily_times: Vec<DailyTime>,
}

fn revision_reply(
    schedule: Value,
    revision: i32,
    changed: bool,
    retained: usize,
    cancelled: usize,
    added: usize,
) -> Value {
    json!({"schedule":schedule,"revision":revision,"changed":changed,"retained_occurrences":retained,
        "cancelled_occurrences":cancelled,"added_occurrences":added})
}

#[cfg(test)]
#[path = "../../../../../../../automation-tests/rust/work_schedules.rs"]
mod tests;
