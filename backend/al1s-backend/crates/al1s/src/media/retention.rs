use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::watch;
use uuid::Uuid;

use crate::storage::Storage;

pub(super) const REVOKE_ARTIFACTS: &str = "
  changed AS (
    UPDATE terminal_artifacts a SET status = 'expired', blob_id = NULL, completed_at = $1,
      staging_cleanup_at = greatest(a.expires_at, $1) + INTERVAL '2 hours',
      row_version = a.row_version + 1
    FROM candidate WHERE a.id = candidate.id
    RETURNING candidate.blob_id
  )
  INSERT INTO gc_jobs (id, blob_id, status, attempt_count, available_at, row_version)
  SELECT gen_random_uuid(), blob_id, 'pending', 0, $1, 1
  FROM (SELECT DISTINCT blob_id FROM changed WHERE blob_id IS NOT NULL) detached
  ON CONFLICT DO NOTHING";

pub(super) async fn quick_test(pool: &PgPool) -> Result<(), sqlx::Error> {
    let query = format!(
        "WITH candidate AS (
           SELECT a.id, a.blob_id FROM terminal_artifacts a JOIN maa_quick_test_sessions s
              ON a.owner_id = s.id AND a.terminal_id = s.terminal_id
           WHERE a.owner_kind = 'quick_test' AND a.status <> 'expired'
             AND s.completed_at <= $1::timestamptz - INTERVAL '24 hours'
           ORDER BY a.id LIMIT 100 FOR UPDATE OF a SKIP LOCKED
         ), {REVOKE_ARTIFACTS}"
    );
    sqlx::query(&query).bind(Utc::now()).execute(pool).await?;
    Ok(())
}

pub(super) async fn failure_review(pool: &PgPool) -> Result<(), sqlx::Error> {
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let reports = sqlx::query_as::<_, (Uuid, Uuid, Uuid, Value)>(
        "SELECT r.report_id, r.terminal_id, r.attempt_id, r.result_diagnostic
         FROM terminal_reports r JOIN execution_attempts a ON a.id = r.attempt_id
           JOIN executions e ON e.id = a.execution_id
           JOIN task_requests t ON t.id = e.task_request_id
         WHERE r.result_diagnostic IS NOT NULL AND r.result_diagnostic <> 'null'::jsonb
           AND r.report_kind = 'attempt_result'
           AND (a.ended_at <= $1::timestamptz - INTERVAL '30 days' OR t.deleted_at IS NOT NULL)
           AND NOT EXISTS (SELECT 1 FROM lineup_recognitions l WHERE l.task_id = t.id)
         ORDER BY r.received_at LIMIT 20 FOR UPDATE OF r SKIP LOCKED",
    )
    .bind(now)
    .fetch_all(&mut *tx)
    .await?;
    if reports.is_empty() {
        return tx.commit().await;
    }
    let mut captures_by_owner = BTreeMap::new();
    for (_, terminal, owner, diagnostic) in &reports {
        captures_by_owner.insert(*owner, (*terminal, captures(diagnostic)));
    }
    let mut owners = Vec::new();
    let mut terminals = Vec::new();
    let mut artifact_ids = Vec::new();
    for (owner, (terminal, ids)) in captures_by_owner {
        for id in ids {
            owners.push(owner);
            terminals.push(terminal);
            artifact_ids.push(id);
        }
    }
    if !artifact_ids.is_empty() {
        let statement = format!(
            "WITH allowed AS (
                SELECT * FROM unnest($2::uuid[], $3::uuid[], $4::uuid[])
                    AS keys(owner_id, terminal_id, artifact_id)
            ), candidate AS (
                SELECT a.id, a.blob_id FROM terminal_artifacts a
                WHERE a.owner_kind = 'formal_attempt' AND a.artifact_kind = 'screenshot'
                  AND EXISTS (
                    SELECT 1 FROM allowed k WHERE k.owner_id = a.owner_id AND k.terminal_id = a.terminal_id
                      AND (k.artifact_id = a.id OR k.artifact_id::text = a.idempotency_key)
                  )
                ORDER BY a.id FOR UPDATE OF a
            ), {REVOKE_ARTIFACTS}"
        );
        sqlx::query(&statement)
            .bind(now)
            .bind(&owners)
            .bind(&terminals)
            .bind(&artifact_ids)
            .execute(&mut *tx)
            .await?;
    }
    let ids: Vec<_> = reports.iter().map(|(id, ..)| *id).collect();
    let terminals: Vec<_> = reports.iter().map(|(_, terminal, ..)| *terminal).collect();
    sqlx::query(
        "UPDATE terminal_reports r SET result_diagnostic = NULL
         FROM unnest($1::uuid[], $2::uuid[]) AS expected(report_id, terminal_id)
         WHERE r.report_id = expected.report_id AND r.terminal_id = expected.terminal_id",
    )
    .bind(&ids)
    .bind(&terminals)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

pub(super) fn captures(diagnostic: &Value) -> BTreeSet<Uuid> {
    super::task::diagnostics::capture_ids(diagnostic).collect()
}

pub(super) async fn staging(
    pool: &PgPool,
    storage: &Storage,
    shutdown: &watch::Receiver<bool>,
) -> Result<(), sqlx::Error> {
    type Row = (Uuid, Uuid, String, DateTime<Utc>, DateTime<Utc>);
    let started = Utc::now();
    let lease = started + TimeDelta::minutes(15);
    let candidates = sqlx::query_as::<_, Row>(
        "WITH candidate AS (
            SELECT id FROM terminal_artifacts
            WHERE status IN ('ready', 'expired') AND staging_cleanup_at <= $1
            ORDER BY staging_cleanup_at, id LIMIT 10 FOR UPDATE SKIP LOCKED
         )
         UPDATE terminal_artifacts a SET staging_cleanup_at = $2
         FROM candidate WHERE a.id = candidate.id
         RETURNING a.id, a.terminal_id, a.object_key, a.expires_at, a.completed_at",
    )
    .bind(started)
    .bind(lease)
    .fetch_all(pool)
    .await?;
    let mut ids = Vec::new();
    let mut next_times = Vec::new();
    for (artifact, terminal, key, expires, completed) in candidates {
        if *shutdown.borrow() {
            break;
        }
        let now = Utc::now();
        let next = if key != format!("artifacts/{terminal}/{artifact}")
            || storage.delete(&key).await.is_err()
        {
            Some(Utc::now() + TimeDelta::minutes(15))
        } else {
            let cutoff = expires.max(completed) + TimeDelta::days(7);
            (now < cutoff).then(|| (now + TimeDelta::days(1)).min(cutoff))
        };
        ids.push(artifact);
        next_times.push(next);
    }
    if !ids.is_empty() {
        sqlx::query(
            "UPDATE terminal_artifacts a SET staging_cleanup_at = settled.next_at
             FROM unnest($1::uuid[], $2::timestamptz[]) AS settled(id, next_at)
             WHERE a.id = settled.id AND a.status IN ('ready', 'expired') AND a.staging_cleanup_at = $3",
        ).bind(&ids).bind(&next_times).bind(lease).execute(pool).await?;
    }
    Ok(())
}

pub(super) async fn technical(pool: &PgPool) -> Result<(), sqlx::Error> {
    let now = Utc::now();
    let cutoff = now - TimeDelta::days(7);
    let mut tx = pool.begin().await?;
    for owner in ["platform", "maa", "information"] {
        sqlx::query(
            "WITH candidate AS (
                SELECT id FROM outbox_events WHERE owner_module = $1 AND status = 'published'
                  AND details_purged_at IS NULL AND published_at <= $2
                ORDER BY published_at, id LIMIT 50 FOR UPDATE SKIP LOCKED
             )
             UPDATE outbox_events o SET payload = '{}'::jsonb, last_error_type = NULL,
               details_purged_at = $3, row_version = o.row_version + 1
             FROM candidate WHERE o.id = candidate.id",
        )
        .bind(owner)
        .bind(cutoff)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "WITH candidate AS (
                SELECT id FROM audit_logs WHERE owner_module = $1
                  AND details_purged_at IS NULL AND created_at <= $2
                ORDER BY created_at, id LIMIT 50 FOR UPDATE SKIP LOCKED
             )
             UPDATE audit_logs a SET details = '{}'::jsonb, details_purged_at = $3
             FROM candidate WHERE a.id = candidate.id",
        )
        .bind(owner)
        .bind(cutoff)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "WITH candidate AS (
            SELECT session_id, sequence FROM maa_quick_test_events WHERE created_at <= $1
            ORDER BY created_at, session_id, sequence LIMIT 50 FOR UPDATE SKIP LOCKED
         )
         DELETE FROM maa_quick_test_events e USING candidate
         WHERE e.session_id = candidate.session_id AND e.sequence = candidate.sequence",
    )
    .bind(cutoff)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}
