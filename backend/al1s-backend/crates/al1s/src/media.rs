use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::retained_logs::{Level, LocalLog};
use crate::storage::Storage;

const BATCH_SIZE: i64 = 20;
const LEASE: Duration = Duration::from_secs(30);
const WORKER: &str = "media-gc";

// This predicate is evaluated again after locking the blob rows. The shared
// reference trigger checks the blob's status under the same row lock.
pub(crate) const BLOB_UNREFERENCED: &str = "
    NOT EXISTS (SELECT 1 FROM meme_template_version_blobs r WHERE r.blob_id = b.id)
    AND NOT EXISTS (SELECT 1 FROM meme_assets r WHERE r.blob_id = b.id)
    AND NOT EXISTS (SELECT 1 FROM lineup_recognitions r WHERE r.blob_id = b.id)
    AND NOT EXISTS (SELECT 1 FROM linux_releases r WHERE r.blob_id = b.id)
    AND NOT EXISTS (SELECT 1 FROM component_releases r WHERE r.blob_id = b.id)
    AND NOT EXISTS (SELECT 1 FROM terminal_artifacts r WHERE r.blob_id = b.id)
    AND NOT EXISTS (SELECT 1 FROM maa_script_version_blobs r WHERE r.blob_id = b.id)
    AND NOT EXISTS (SELECT 1 FROM maa_quick_test_blobs r WHERE r.blob_id = b.id)
    AND NOT EXISTS (SELECT 1 FROM execution_snapshot_blobs r WHERE r.blob_id = b.id)";

#[derive(Debug)]
struct Claim {
    job: Uuid,
    blob: Uuid,
    job_version: i32,
    blob_version: i32,
}

#[derive(Debug)]
pub(crate) struct BatchOutcome {
    pub claimed: i32,
    pub deleted: i32,
    pub failed: i32,
    pub stale: i32,
}

pub(crate) async fn run(
    pool: PgPool,
    storage: Storage,
    mut ready: watch::Receiver<bool>,
    mut shutdown: watch::Receiver<bool>,
    logs: mpsc::Sender<LocalLog>,
) {
    let ready = tokio::select! {
        _ = shutdown.changed() => false,
        status = ready.wait_for(|ready| *ready) => status.is_ok(),
    };
    if !ready {
        if !*shutdown.borrow() {
            let _ = shutdown.changed().await;
        }
        return;
    }
    while !*shutdown.borrow() {
        if run_cycle(&pool, &storage, &shutdown).await.is_err() {
            report(&logs, "media_cleanup_failed");
        }
        if !*shutdown.borrow()
            && retention::staging(&pool, &storage, &shutdown)
                .await
                .is_err()
        {
            report(&logs, "artifact_staging_cleanup_failed");
        }
        if !*shutdown.borrow() && retention::technical(&pool).await.is_err() {
            report(&logs, "technical_cleanup_failed");
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(Duration::from_secs(30)) => (),
        }
    }
}

fn report(logs: &mpsc::Sender<LocalLog>, event: &str) {
    let _ = logs.try_send(LocalLog {
        occurred_at: Utc::now(),
        level: Level::Error,
        message: event.to_owned(),
    });
}

async fn run_cycle(
    pool: &PgPool,
    storage: &Storage,
    shutdown: &watch::Receiver<bool>,
) -> Result<(), sqlx::Error> {
    retention::failure_review(pool).await?;
    if *shutdown.borrow() {
        return Ok(());
    }
    retention::quick_test(pool).await?;
    if *shutdown.borrow() {
        return Ok(());
    }
    let request = claim_request(pool).await?;
    let result = delete_batch(pool, storage, shutdown).await;
    if let Some((id, attempt)) = request {
        settle_request(pool, id, attempt, result.as_ref().ok()).await?;
    }
    result.map(|_| ())
}

async fn claim_request(pool: &PgPool) -> Result<Option<(Uuid, i32)>, sqlx::Error> {
    let row = sqlx::query_as::<_, (Uuid, i32, String)>(
        "WITH candidate AS (
            SELECT id FROM storage_gc_requests
            WHERE status = 'pending' OR (status = 'processing' AND locked_until <= $1)
            ORDER BY requested_at, id LIMIT 1 FOR UPDATE SKIP LOCKED
        )
        UPDATE storage_gc_requests r
        SET status = CASE WHEN attempt_count >= 3 THEN 'failed' ELSE 'processing' END,
            completed_at = CASE WHEN attempt_count >= 3 THEN $1 ELSE NULL END,
            locked_until = CASE WHEN attempt_count >= 3 THEN NULL ELSE $1 + INTERVAL '30 minutes' END,
            error_type = CASE WHEN attempt_count >= 3 THEN 'WorkerLeaseExpired' ELSE NULL END,
            attempt_count = LEAST(attempt_count + 1, 3)
        FROM candidate WHERE r.id = candidate.id
        RETURNING r.id, r.attempt_count, r.status",
    )
    .bind(Utc::now())
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(id, attempt, status)| (status == "processing").then_some((id, attempt))))
}

async fn settle_request(
    pool: &PgPool,
    id: Uuid,
    attempt: i32,
    outcome: Option<&BatchOutcome>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE storage_gc_requests SET
            status = $4, completed_at = $3, locked_until = NULL, error_type = $5,
            claimed = coalesce($6, claimed), deleted = coalesce($7, deleted),
            failed = coalesce($8, failed), stale = coalesce($9, stale)
        WHERE id = $1 AND status = 'processing' AND attempt_count = $2 AND locked_until > $3",
    )
    .bind(id)
    .bind(attempt)
    .bind(Utc::now())
    .bind(if outcome.is_some() {
        "completed"
    } else {
        "failed"
    })
    .bind(outcome.is_none().then_some("DatabaseError"))
    .bind(outcome.map(|value| value.claimed))
    .bind(outcome.map(|value| value.deleted))
    .bind(outcome.map(|value| value.failed))
    .bind(outcome.map(|value| value.stale))
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn delete_batch(
    pool: &PgPool,
    storage: &Storage,
    shutdown: &watch::Receiver<bool>,
) -> Result<BatchOutcome, sqlx::Error> {
    if *shutdown.borrow() {
        return Ok(BatchOutcome {
            claimed: 0,
            deleted: 0,
            failed: 0,
            stale: 0,
        });
    }
    let deadline = Instant::now() + LEASE;
    let mut tx = pool.begin().await?;
    let claims = claim_jobs(&mut tx, Utc::now()).await?;
    let mut prepared = prepare_jobs(&mut tx, &claims).await?;
    tx.commit().await?;

    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for claim in &claims {
        match prepared.remove(&claim.blob) {
            None => failed.push((claim, "BlobStateConflict")),
            Some((object_key, version)) => {
                if *shutdown.borrow() || Instant::now() >= deadline {
                    continue;
                }
                match timeout_at(deadline, storage.delete(&object_key)).await {
                    Ok(Ok(())) => removed.push((claim, version)),
                    Ok(Err(error_type)) => failed.push((claim, error_type)),
                    Err(_) => break,
                }
            }
        }
    }
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let deleted_count = finish_deletions(&mut tx, &removed, now).await?;
    let failed_count = finish_failures(&mut tx, &failed, now).await?;
    tx.commit().await?;
    let claimed = claims.len() as i32;
    Ok(BatchOutcome {
        claimed,
        deleted: deleted_count,
        failed: failed_count,
        stale: claimed - deleted_count - failed_count,
    })
}

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/media.rs"]
mod media_tests;

async fn claim_jobs(
    tx: &mut Transaction<'_, Postgres>,
    now: DateTime<Utc>,
) -> Result<Vec<Claim>, sqlx::Error> {
    let statement = format!(
        "WITH candidate AS (
            SELECT j.id FROM gc_jobs j JOIN blob_objects b ON b.id = j.blob_id
            WHERE ((j.status = 'pending' AND j.available_at <= $1)
                   OR (j.status = 'processing' AND j.locked_until <= $1))
              AND {BLOB_UNREFERENCED}
            ORDER BY j.available_at, j.created_at, j.id LIMIT $2
            FOR UPDATE OF j SKIP LOCKED
        ), claimed AS (
            UPDATE gc_jobs j SET status = 'processing', locked_by = $3,
                locked_until = $1 + INTERVAL '30 seconds', row_version = j.row_version + 1
            FROM candidate WHERE j.id = candidate.id
            RETURNING j.id, j.blob_id, j.row_version
        )
        SELECT c.id, c.blob_id, c.row_version, b.row_version
        FROM claimed c JOIN blob_objects b ON b.id = c.blob_id"
    );
    let rows = sqlx::query_as::<_, (Uuid, Uuid, i32, i32)>(&statement)
        .bind(now)
        .bind(BATCH_SIZE)
        .bind(WORKER)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(job, blob, job_version, blob_version)| Claim {
            job,
            blob,
            job_version,
            blob_version,
        })
        .collect())
}

async fn prepare_jobs(
    tx: &mut Transaction<'_, Postgres>,
    claims: &[Claim],
) -> Result<BTreeMap<Uuid, (String, i32)>, sqlx::Error> {
    if claims.is_empty() {
        return Ok(BTreeMap::new());
    }
    let ids: Vec<_> = claims.iter().map(|claim| claim.blob).collect();
    let versions: Vec<_> = claims.iter().map(|claim| claim.blob_version).collect();
    let locked = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM blob_objects WHERE id = ANY($1) ORDER BY id FOR UPDATE SKIP LOCKED",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    let statement = format!(
        "UPDATE blob_objects b SET status = 'deleting', row_version = b.row_version + 1
         FROM unnest($1::uuid[], $2::int[]) AS expected(id, row_version)
         WHERE b.id = expected.id AND b.row_version = expected.row_version AND b.id = ANY($3)
           AND b.status IN ('pending', 'ready', 'quarantined', 'deleting')
           AND {BLOB_UNREFERENCED}
         RETURNING b.id, b.object_key, b.row_version"
    );
    let rows = sqlx::query_as::<_, (Uuid, String, i32)>(&statement)
        .bind(&ids)
        .bind(&versions)
        .bind(&locked)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, key, version)| (id, (key, version)))
        .collect())
}

async fn finish_deletions(
    tx: &mut Transaction<'_, Postgres>,
    removed: &[(&Claim, i32)],
    now: DateTime<Utc>,
) -> Result<i32, sqlx::Error> {
    if removed.is_empty() {
        return Ok(0);
    }
    let ids: Vec<_> = removed.iter().map(|(claim, _)| claim.job).collect();
    let versions: Vec<_> = removed.iter().map(|(claim, _)| claim.job_version).collect();
    let blob_versions: Vec<_> = removed.iter().map(|(_, version)| *version).collect();
    let outcome = sqlx::query(
        "WITH fenced AS (
            SELECT j.id, j.blob_id, expected.blob_version
            FROM unnest($1::uuid[], $2::int[], $3::int[]) AS expected(id, job_version, blob_version)
            JOIN gc_jobs j ON j.id = expected.id AND j.row_version = expected.job_version
            WHERE j.status = 'processing' AND j.locked_by = $4
            FOR UPDATE OF j
        ), deleted AS (
            UPDATE blob_objects b SET status = 'deleted', deleted_at = $5, row_version = b.row_version + 1
            FROM fenced WHERE b.id = fenced.blob_id AND b.row_version = fenced.blob_version
              AND b.status = 'deleting'
            RETURNING b.id
        )
        UPDATE gc_jobs j SET status = 'completed', completed_at = $5, locked_by = NULL,
            locked_until = NULL, last_error_type = NULL, row_version = j.row_version + 1
        FROM fenced JOIN deleted ON deleted.id = fenced.blob_id WHERE j.id = fenced.id",
    ).bind(&ids).bind(&versions).bind(&blob_versions).bind(WORKER).bind(now)
        .execute(&mut **tx).await?;
    Ok(outcome.rows_affected() as i32)
}

async fn finish_failures(
    tx: &mut Transaction<'_, Postgres>,
    failed: &[(&Claim, &str)],
    now: DateTime<Utc>,
) -> Result<i32, sqlx::Error> {
    if failed.is_empty() {
        return Ok(0);
    }
    let ids: Vec<_> = failed.iter().map(|(claim, _)| claim.job).collect();
    let versions: Vec<_> = failed.iter().map(|(claim, _)| claim.job_version).collect();
    let errors: Vec<_> = failed.iter().map(|(_, error)| *error).collect();
    let outcome = sqlx::query(
        "UPDATE gc_jobs j SET
            status = CASE WHEN j.attempt_count + 1 >= 8 THEN 'dead_letter' ELSE 'pending' END,
            attempt_count = j.attempt_count + 1,
            available_at = $5::timestamptz + make_interval(secs => LEAST(900, 5 * (1 << LEAST(8, j.attempt_count)))),
            locked_by = NULL, locked_until = NULL, last_error_type = failed.kind, row_version = j.row_version + 1
        FROM unnest($1::uuid[], $2::int[], $3::text[]) AS failed(id, expected_version, kind)
        WHERE j.id = failed.id AND j.row_version = failed.expected_version
          AND j.status = 'processing' AND j.locked_by = $4",
    ).bind(&ids).bind(&versions).bind(&errors).bind(WORKER).bind(now)
        .execute(&mut **tx).await?;
    Ok(outcome.rows_affected() as i32)
}
mod retention;
pub(crate) mod task;
