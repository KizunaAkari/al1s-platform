use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Row, postgres::PgRow};
use uuid::Uuid;

use crate::media::BLOB_UNREFERENCED;

const REQUEST_FIELDS: &str = "id, status, requested_at, completed_at, attempt_count, claimed,
    deleted, failed, stale, error_type";

pub async fn messaging(pool: &PgPool) -> Result<impl Serialize, sqlx::Error> {
    let (pending, processing, dead_letter, oldest_pending_at) =
        sqlx::query_as::<_, (i64, i64, i64, Option<DateTime<Utc>>)>(
            "SELECT count(*) FILTER (WHERE status = 'pending'),
                count(*) FILTER (WHERE status = 'processing'),
                count(*) FILTER (WHERE status = 'dead_letter'),
                min(created_at) FILTER (WHERE status = 'pending')
         FROM outbox_events WHERE status IN ('pending', 'processing', 'dead_letter')",
        )
        .fetch_one(pool)
        .await?;
    Ok(
        serde_json::json!({ "pending": pending, "processing": processing, "dead_letter": dead_letter,
         "oldest_pending_at": oldest_pending_at }),
    )
}

pub async fn storage(pool: &PgPool) -> Result<impl Serialize, sqlx::Error> {
    // Match blob_references.py. This aggregate is a read-only estimate; deletion
    // requires a separate lease and reference check at the storage worker.
    let statement = format!(
        "SELECT
            (SELECT count(*) FROM blob_objects WHERE status = 'pending') AS pending_blobs,
            (SELECT count(*) FROM blob_objects WHERE status = 'quarantined') AS quarantined_blobs,
            jobs.pending_gc_jobs, jobs.processing_gc_jobs, jobs.dead_letter_gc_jobs,
            ready.reclaimable_blobs, ready.reclaimable_bytes
         FROM (
            SELECT count(*) FILTER (WHERE status = 'pending') AS pending_gc_jobs,
                   count(*) FILTER (WHERE status = 'processing') AS processing_gc_jobs,
                   count(*) FILTER (WHERE status = 'dead_letter') AS dead_letter_gc_jobs
            FROM gc_jobs WHERE status IN ('pending', 'processing', 'dead_letter')
         ) AS jobs CROSS JOIN (
            SELECT count(*) AS reclaimable_blobs, coalesce(sum(b.size_bytes), 0)::bigint AS reclaimable_bytes
            FROM gc_jobs j JOIN blob_objects b ON b.id = j.blob_id
            WHERE b.status <> 'deleted'
              AND ((j.status = 'pending' AND j.available_at <= $1)
                OR (j.status = 'processing' AND j.locked_until <= $1))
              AND {BLOB_UNREFERENCED}
         ) AS ready",
    );
    let row = sqlx::query(&statement)
        .bind(Utc::now())
        .fetch_one(pool)
        .await?;
    Ok(serde_json::json!({
        "pending_blobs": row.try_get::<i64, _>("pending_blobs")?,
        "quarantined_blobs": row.try_get::<i64, _>("quarantined_blobs")?,
        "pending_gc_jobs": row.try_get::<i64, _>("pending_gc_jobs")?,
        "processing_gc_jobs": row.try_get::<i64, _>("processing_gc_jobs")?,
        "dead_letter_gc_jobs": row.try_get::<i64, _>("dead_letter_gc_jobs")?,
        "reclaimable_blobs": row.try_get::<i64, _>("reclaimable_blobs")?,
        "reclaimable_bytes": row.try_get::<i64, _>("reclaimable_bytes")?,
        "automatic_interval_seconds": 30,
    }))
}

pub async fn latest_cleanup(pool: &PgPool) -> Result<impl Serialize, sqlx::Error> {
    let statement = format!(
        "SELECT {REQUEST_FIELDS} FROM storage_gc_requests
        ORDER BY requested_at DESC, id DESC LIMIT 1"
    );
    sqlx::query(&statement)
        .fetch_optional(pool)
        .await?
        .map(cleanup_json)
        .transpose()
}

pub async fn request_cleanup(pool: &PgPool) -> Result<impl Serialize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let insert = format!(
        "INSERT INTO storage_gc_requests
           (id, status, requested_at, attempt_count, claimed, deleted, failed, stale)
         VALUES ($1, 'pending', $2, 0, 0, 0, 0, 0)
         ON CONFLICT DO NOTHING RETURNING {REQUEST_FIELDS}"
    );
    let row = match sqlx::query(&insert)
        .bind(Uuid::new_v4())
        .bind(Utc::now())
        .fetch_optional(&mut *tx)
        .await?
    {
        Some(row) => row,
        None => {
            // The unique active index can wait on a competing submission. A
            // separate SELECT at read committed sees the row that won.
            let query = format!(
                "SELECT {REQUEST_FIELDS} FROM storage_gc_requests
                WHERE status IN ('pending', 'processing') LIMIT 1"
            );
            sqlx::query(&query).fetch_one(&mut *tx).await?
        }
    };
    let output = cleanup_json(row)?;
    tx.commit().await?;
    Ok(output)
}

fn cleanup_json(row: PgRow) -> Result<serde_json::Value, sqlx::Error> {
    Ok(serde_json::json!({
            "id": row.try_get::<Uuid, _>("id")?,
            "status": row.try_get::<String, _>("status")?,
            "requested_at": row.try_get::<DateTime<Utc>, _>("requested_at")?,
            "completed_at": row.try_get::<Option<DateTime<Utc>>, _>("completed_at")?,
            "attempt_count": row.try_get::<i32, _>("attempt_count")?,
            "claimed": row.try_get::<i32, _>("claimed")?,
            "deleted": row.try_get::<i32, _>("deleted")?,
            "failed": row.try_get::<i32, _>("failed")?,
            "stale": row.try_get::<i32, _>("stale")?,
            "error_type": row.try_get::<Option<String>, _>("error_type")?,
    }))
}
