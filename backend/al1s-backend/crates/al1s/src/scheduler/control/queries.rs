use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use super::{
    Action, CURSOR_INVALID, EXECUTION_MISSING, Error, OrdinalCursor, Page, SCHEDULE_MISSING, Scope,
    Sort, Store, TASK_MISSING, TimestampCursor,
};
use crate::page_cursor::{self, ordinal_token, time_token};

fn timestamp_cursor(cursor: Option<&str>) -> Result<TimestampCursor, Error> {
    page_cursor::timestamp(cursor).map_err(|_| CURSOR_INVALID)
}

fn ordinal_cursor(cursor: Option<&str>) -> Result<OrdinalCursor, Error> {
    page_cursor::ordinal(cursor).map_err(|_| CURSOR_INVALID)
}

struct PageBuilder<T> {
    items: Vec<Value>,
    last: Option<T>,
}

impl<T> PageBuilder<T> {
    fn new(limit: u8) -> Self {
        Self {
            items: Vec::with_capacity(usize::from(limit)),
            last: None,
        }
    }
    fn push(&mut self, position: T, item: Value) {
        self.last = Some(position);
        self.items.push(item);
    }
    fn finish(self, limit: u8, encode: impl FnOnce(T) -> String) -> Page {
        let next_cursor = self
            .last
            .filter(|_| self.items.len() == usize::from(limit))
            .map(encode);
        Page {
            items: self.items,
            next_cursor,
        }
    }
}

pub(super) async fn task_view(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object('task_id',t.id,'name',t.name,'task_type',t.task_type,
           'lifecycle_status',t.lifecycle_status,'schedule_id',s.id,'schedule_status',s.status,
           'occurrence_count',(SELECT count(*) FROM plan_occurrences o WHERE o.task_request_id=t.id),
           'created_at',t.created_at,'row_version',t.row_version)
         FROM task_requests t LEFT JOIN task_schedules s ON s.task_request_id=t.id
         WHERE t.id=$1 AND t.deleted_at IS NULL",
    ).bind(id).fetch_optional(&mut **tx).await
}

impl Store {
    pub(crate) async fn task(&self, id: Uuid) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        let value = task_view(&mut tx, id).await?.ok_or(TASK_MISSING)?;
        tx.commit().await?;
        Ok(value)
    }

    pub(crate) async fn history(&self, cursor: Option<&str>, limit: u8) -> Result<Page, Error> {
        let (at, id) = timestamp_cursor(cursor)?.unzip();
        let rows=sqlx::query(
            "WITH page AS MATERIALIZED (
               SELECT id,name,task_type,lifecycle_status,source_module,logical_content_id,record_video,
                 created_at,completed_at,row_version FROM task_requests WHERE deleted_at IS NULL
                 AND (task_type IN ('single','batch') OR lifecycle_status<>'active')
                 AND ($1::timestamptz IS NULL OR (created_at,id)<($1,$2))
               ORDER BY created_at DESC,id DESC LIMIT $3
             ), batch_stats AS (
               SELECT b.task_id,b.item_count,
                   count(e.id) FILTER(WHERE e.status='ended' AND e.result='success') AS success,
                   count(e.id) FILTER(WHERE e.status='running') AS running,
                   count(e.id) FILTER(WHERE e.status='queued') AS queued
               FROM page p JOIN lineup_batches b ON b.task_id=p.id AND p.task_type='batch'
               LEFT JOIN executions e ON e.task_request_id=b.task_id GROUP BY b.task_id,b.item_count
             )
             SELECT p.id,p.created_at,p.task_type,p.lifecycle_status,x.status AS execution_status,
                 b.item_count,b.success,b.running,b.queued,
                 jsonb_build_object('task_id',p.id,'name',p.name,'task_type',p.task_type,
                    'lifecycle_status',p.lifecycle_status,'source_module',p.source_module,
                    'logical_content_id',p.logical_content_id,'record_video',p.record_video,
                    'created_at',p.created_at,'completed_at',p.completed_at,'row_version',p.row_version,
                    'schedule_status',s.status,'latest_execution_id',x.id,
                    'latest_execution_status',x.status,'latest_result',x.result) AS item
             FROM page p LEFT JOIN task_schedules s ON s.task_request_id=p.id
             LEFT JOIN LATERAL (SELECT id,status,result FROM executions WHERE task_request_id=p.id
               ORDER BY created_at DESC,id DESC LIMIT 1) x ON true
             LEFT JOIN batch_stats b ON b.task_id=p.id
             ORDER BY p.created_at DESC,p.id DESC",
        ).bind(at).bind(id).bind(i64::from(limit)).fetch_all(&self.pool).await?;
        let mut page = PageBuilder::new(limit);
        for row in rows {
            let mut value = row.try_get::<Value, _>("item")?;
            let kind = row.try_get::<&str, _>("task_type")?;
            let lifecycle = row.try_get::<&str, _>("lifecycle_status")?;
            let latest = row.try_get::<Option<&str>, _>("execution_status")?;
            let (cancel, delete) = task_actions(kind, lifecycle, latest);
            value["cancel"] = json!(cancel);
            value["delete"] = json!(delete);
            value["batch_summary"] = Value::Null;
            if let Some(count) = row.try_get::<Option<i32>, _>("item_count")? {
                value["name"] = json!(format!("阵容识别 · {count} 张"));
                value["batch_summary"] = batch_summary(
                    lifecycle,
                    count,
                    row.try_get("success")?,
                    row.try_get("running")?,
                    row.try_get("queued")?,
                );
            } else if value["source_module"] == "lineup" {
                value["name"] = json!("阵容识别 · 1 张");
            }
            page.push((row.try_get("created_at")?, row.try_get("id")?), value);
        }
        Ok(page.finish(limit, |(time, id)| time_token(time, id)))
    }

    pub(crate) async fn active_schedules(
        &self,
        cursor: Option<&str>,
        limit: u8,
        sort: Sort,
    ) -> Result<Page, Error> {
        let (at, id) = timestamp_cursor(cursor)?.unzip();
        let (compare, order) = match sort {
            Sort::Asc => (">", "ASC"),
            Sort::Desc => ("<", "DESC"),
        };
        let query=format!(
            "WITH page AS MATERIALIZED (
                SELECT s.*,t.name FROM task_schedules s JOIN task_requests t ON t.id=s.task_request_id
                WHERE t.deleted_at IS NULL AND s.status IN ('active','paused','terminating')
                 AND ($1::timestamptz IS NULL OR (s.updated_at,s.id){compare}($1,$2))
                ORDER BY s.updated_at {order},s.id {order} LIMIT $3
             ), ranked AS (
                SELECT o.id,o.schedule_id, o.status,
                    CASE WHEN o.status<>'cancelled' THEN count(*) FILTER(WHERE o.status<>'cancelled')
                      OVER(PARTITION BY o.schedule_id ORDER BY o.scheduled_for ASC NULLS LAST,o.ordinal,o.id)
                    END AS display
                FROM page JOIN plan_occurrences o ON o.schedule_id=page.id
             ), stats AS (
                SELECT r.schedule_id,count(*) FILTER(WHERE r.status='planned') planned,
                  count(*) FILTER(WHERE r.status='materialized') materialized,
                  count(*) FILTER(WHERE r.status='skipped') skipped,
                  count(*) FILTER(WHERE r.status='cancelled') cancelled,
                  count(*) FILTER(WHERE r.status='materialized' AND e.status IN ('waiting','queued','running')) busy,
                  min(r.display) FILTER(WHERE e.status='running') current_ordinal,
                  min(r.display) FILTER(WHERE r.status='planned' OR e.status IN ('waiting','queued')) next_ordinal
                FROM ranked r LEFT JOIN executions e ON e.occurrence_id=r.id GROUP BY r.schedule_id
             )
             SELECT p.id,p.updated_at,p.status,p.schedule_type,
               jsonb_build_object('task_id',p.task_request_id,'schedule_id',p.id,'name',p.name,
                 'schedule_type',p.schedule_type,'status',p.status,'timezone',p.timezone,
                 'start_date',p.start_date,'end_date',p.end_date,'daily_times',coalesce(times.value,'[]'::jsonb),
                 'current_revision',p.current_revision,'total_occurrences',p.total_occurrences,
                 'settled_occurrences',greatest(0,p.total_occurrences-coalesce(a.planned,0)-coalesce(a.busy,0)),
                 'planned_occurrences',coalesce(a.planned,0),'materialized_occurrences',coalesce(a.materialized,0),
                 'skipped_occurrences',coalesce(a.skipped,0),'cancelled_occurrences',coalesce(a.cancelled,0),
                 'current_occurrence_ordinal',a.current_ordinal,'next_occurrence_ordinal',a.next_ordinal,
                 'row_version',p.row_version,'updated_at',p.updated_at) AS item
             FROM page p LEFT JOIN stats a ON a.schedule_id=p.id
             LEFT JOIN task_schedule_revisions r ON r.schedule_id=p.id AND r.revision=p.current_revision
             LEFT JOIN LATERAL (SELECT jsonb_agg(t.local_time ORDER BY t.ordinal) AS value
                   FROM task_schedule_revision_times t WHERE t.schedule_revision_id=r.id) times ON true
             ORDER BY p.updated_at {order},p.id {order}",
        );
        let rows = sqlx::query(&query)
            .bind(at)
            .bind(id)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await?;
        let mut page = PageBuilder::new(limit);
        for row in rows {
            let mut value = row.try_get::<Value, _>("item")?;
            let (pause, resume, terminate, revise) =
                schedule_actions(row.try_get("status")?, row.try_get("schedule_type")?);
            value["pause"] = json!(pause);
            value["resume"] = json!(resume);
            value["terminate"] = json!(terminate);
            value["revise"] = json!(revise);
            page.push((row.try_get("updated_at")?, row.try_get("id")?), value);
        }
        Ok(page.finish(limit, |(at, id)| time_token(at, id)))
    }

    pub(crate) async fn occurrences(
        &self,
        schedule: Uuid,
        cursor: Option<&str>,
        limit: u8,
        scope: Scope,
    ) -> Result<Page, Error> {
        let (ordinal, id) = ordinal_cursor(cursor)?.unzip();
        let mut tx = self.pool.begin().await?;
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM task_schedules WHERE id=$1)",
        )
        .bind(schedule)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            return Err(SCHEDULE_MISSING);
        }
        let (project, filter) = match scope {
            Scope::Current => (
                "row_number() OVER(ORDER BY o.scheduled_for ASC NULLS LAST,o.ordinal,o.id)",
                "o.status<>'cancelled'",
            ),
            Scope::History => ("NULL::bigint", "o.status='cancelled'"),
        };
        let query=format!(
            "WITH ranked AS (
                SELECT o.*,{project} AS display FROM plan_occurrences o WHERE o.schedule_id=$1 AND {filter}
             )
             SELECT o.id,coalesce(o.display,o.ordinal) AS position,
                jsonb_build_object('occurrence_id',o.id,'schedule_revision_id',o.schedule_revision_id,
                 'schedule_revision',r.revision,'display_ordinal',o.display,'history_ordinal',o.ordinal,
                 'scheduled_for',o.scheduled_for,'status',o.status,'execution_id',e.id,
                 'execution_status',e.status,'execution_result',e.result) AS item
             FROM ranked o LEFT JOIN task_schedule_revisions r ON r.id=o.schedule_revision_id
                LEFT JOIN executions e ON e.occurrence_id=o.id
             WHERE ($2::bigint IS NULL OR (coalesce(o.display,o.ordinal),o.id)>($2,$3))
             ORDER BY position,o.id LIMIT $4",
        );
        let rows = sqlx::query(&query)
            .bind(schedule)
            .bind(ordinal)
            .bind(id)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let mut page = PageBuilder::new(limit);
        for row in rows {
            page.push(
                (row.try_get("position")?, row.try_get("id")?),
                row.try_get("item")?,
            );
        }
        Ok(page.finish(limit, |(o, id)| ordinal_token(o, id)))
    }

    pub(crate) async fn execution(&self, id: Uuid) -> Result<Value, Error> {
        let value=sqlx::query_scalar::<_,Value>(
            "WITH attempts AS MATERIALIZED (
               SELECT id AS attempt_id,attempt_no,status,result,available_at,enqueued_at,started_at,
                   ended_at,error_code,retryable,failure_phase FROM execution_attempts
                WHERE execution_id=$1 ORDER BY attempt_no,id LIMIT 101
             ), transitions AS (
               SELECT id AS transition_id,aggregate_type,aggregate_id,from_status,to_status,
                   actor_type,reason_code,correlation_id,occurred_at FROM state_transitions
                WHERE (aggregate_type='execution' AND aggregate_id=$1)
                   OR (aggregate_type='execution_attempt' AND aggregate_id IN (SELECT attempt_id FROM attempts))
                ORDER BY occurred_at,id LIMIT 100
             )
             SELECT jsonb_build_object('execution_id',e.id,'task_request_id',e.task_request_id,
               'occurrence_id',e.occurrence_id,'terminal_id',e.terminal_id,'target_device_id',e.target_device_id,
               'status',e.status,'result',e.result,'timeout_at',e.timeout_at,'cancel_requested_at',e.cancel_requested_at,
               'cancel_reason',e.cancel_reason,'cancel_deadline_at',e.cancel_deadline_at,
               'cancel_delivery_delayed',e.cancel_delivery_delayed,'cancel_delivery_note',e.cancel_delivery_note,
               'created_at',e.created_at,'queued_at',e.queued_at,'started_at',e.started_at,'ended_at',e.ended_at,
               'row_version',e.row_version,
               'snapshot',CASE WHEN s.id IS NULL THEN NULL ELSE jsonb_build_object(
                   'snapshot_id',s.id,'source_module',s.source_module,'logical_content_id',s.logical_content_id,
                   'revision_id',s.revision_id,'schema_version',s.schema_version,'manifest_hash',s.manifest_hash,
                   'terminal_id',s.terminal_id,'target_device_id',s.target_device_id,'timeout_seconds',s.timeout_seconds,
                   'max_retries',s.max_retries,'record_video',s.record_video,'created_at',s.created_at) END,
               'attempts',coalesce((SELECT jsonb_agg(to_jsonb(a) ORDER BY a.attempt_no,a.attempt_id) FROM attempts a),'[]'::jsonb),
               'transitions',coalesce((SELECT jsonb_agg(to_jsonb(t) ORDER BY t.occurred_at,t.transition_id) FROM transitions t),'[]'::jsonb))
             FROM executions e LEFT JOIN execution_snapshots s ON s.execution_id=e.id WHERE e.id=$1",
        ).bind(id).fetch_optional(&self.pool).await?.ok_or(EXECUTION_MISSING)?;
        if value["snapshot"].is_null() {
            return Err(Error::Conflict(
                "execution_snapshot_missing",
                "Execution snapshot is missing",
            ));
        }
        Ok(value)
    }
}

fn task_actions(kind: &str, lifecycle: &str, latest: Option<&str>) -> (Action, Action) {
    let cancel = if !matches!(kind, "single" | "batch") {
        Action::refuse(
            "task_cancel_requires_single",
            "Loop and timed tasks must be terminated through their schedule",
        )
    } else if lifecycle != "active"
        || (kind == "single" && matches!(latest, Some("ended" | "cancelled" | "timed_out")))
    {
        Action::refuse(
            "task_not_cancellable",
            "Task is already in a terminal state",
        )
    } else {
        Action::allow()
    };
    let delete = if lifecycle == "active" {
        Action::refuse(
            "active_task_delete_forbidden",
            "Active tasks must be cancelled or terminated before deleting history",
        )
    } else {
        Action::allow()
    };
    (cancel, delete)
}

fn schedule_actions(status: &str, kind: &str) -> (Action, Action, Action, Action) {
    let allowed = Action::allow();
    let terminating = Action::refuse(
        "schedule_terminating",
        "Schedule termination is already in progress",
    );
    let (pause, resume, terminate) = match status {
        "active" => (
            allowed,
            Action::refuse(
                "schedule_not_paused",
                "Only paused schedules can be resumed",
            ),
            allowed,
        ),
        "paused" => (
            Action::refuse("schedule_already_paused", "Schedule is already paused"),
            allowed,
            allowed,
        ),
        _ => (terminating, terminating, terminating),
    };
    let revise = if kind == "timed" && matches!(status, "active" | "paused") {
        allowed
    } else {
        Action::refuse(
            "schedule_revision_requires_active_timed",
            "Only active or paused timed schedules can be revised",
        )
    };
    (pause, resume, terminate, revise)
}

fn batch_summary(lifecycle: &str, total: i32, success: i64, running: i64, queued: i64) -> Value {
    let (status, result) = match lifecycle {
        "active" => (
            if running > 0 {
                "running"
            } else if queued > 0 {
                "queued"
            } else {
                "waiting"
            },
            None,
        ),
        "cancelled" => ("cancelled", None),
        _ => (
            "ended",
            Some(if total > 0 && success == i64::from(total) {
                "success"
            } else {
                "failure"
            }),
        ),
    };
    json!({"image_count":total,"execution_status":status,"result":result})
}

#[cfg(test)]
#[path = "../../../../../../../automation-tests/rust/work_queries.rs"]
mod tests;
