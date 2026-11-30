use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Failure, identity};
use crate::storage::Storage;

pub(super) const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
pub(super) const MAX_IMAGE: usize = 16 * 1024 * 1024;

pub(super) enum Evidence {
    Pending,
    Unavailable,
    Image(Vec<u8>),
}
#[derive(PartialEq, Eq)]
enum State {
    Pending,
    Unavailable,
    Ready(String, i64, String),
}

async fn state(pool: &PgPool, ids: [Uuid; 5]) -> Result<State, sqlx::Error> {
    let [task, execution, attempt, terminal, capture] = ids;
    let now = Utc::now();
    let eligible=sqlx::query_scalar::<_,bool>(
        "SELECT EXISTS(SELECT 1 FROM terminal_reports r JOIN execution_attempts a ON a.id=r.attempt_id
         JOIN executions e ON e.id=a.execution_id JOIN task_requests t ON t.id=e.task_request_id
         WHERE t.id=$1 AND t.deleted_at IS NULL AND e.id=$2 AND a.id=$3
           AND a.ended_at>$5-INTERVAL '30 days' AND r.terminal_id=$4 AND r.report_kind='attempt_result'
           AND r.disposition='accepted' AND r.detail_confirmed_at IS NULL)",
    ).bind(task).bind(execution).bind(attempt).bind(terminal).bind(now).fetch_one(pool).await?;
    if !eligible {
        return Ok(State::Unavailable);
    }
    let row=sqlx::query_as::<_,(String,DateTime<Utc>,Option<String>,Option<i64>,Option<String>,Option<String>,Option<String>)>(
        "SELECT a.status,a.expires_at,b.object_key,b.size_bytes,b.sha256,b.status,b.media_type
         FROM terminal_artifacts a LEFT JOIN blob_objects b ON b.id=a.blob_id
         WHERE a.terminal_id=$1 AND a.owner_id=$2 AND a.owner_kind='formal_attempt' AND a.artifact_kind='screenshot'
           AND (a.id=$3 OR a.idempotency_key=$3::uuid::text) LIMIT 1",
    ).bind(terminal).bind(attempt).bind(capture).fetch_optional(pool).await?;
    Ok(match row {
        None => State::Pending,
        Some((s, expires, ..)) if s == "pending" && expires > now => State::Pending,
        Some((s, _, Some(key), Some(size), Some(hash), Some(blob), Some(media)))
            if s == "ready" && blob == "ready" && media == "image/png" =>
        {
            State::Ready(key, size, hash)
        }
        _ => State::Unavailable,
    })
}

pub(super) async fn read(
    pool: &PgPool,
    storage: &Storage,
    payload: &Value,
) -> Result<Evidence, Failure> {
    let keys = [
        "task_id",
        "execution_id",
        "attempt_id",
        "terminal_id",
        "capture_id",
    ];
    let [
        Some(task),
        Some(execution),
        Some(attempt),
        Some(terminal),
        Some(capture),
    ] = keys.map(|key| identity(payload, key))
    else {
        return Ok(Evidence::Unavailable);
    };
    let ids = [task, execution, attempt, terminal, capture];
    let evidence = state(pool, ids)
        .await
        .map_err(|_| Failure::unavailable("SQLAlchemyError"))?;
    let State::Ready(key, size, hash) = &evidence else {
        return Ok(if evidence == State::Pending {
            Evidence::Pending
        } else {
            Evidence::Unavailable
        });
    };
    if !(1..=MAX_IMAGE as i64).contains(size) {
        return Err(Failure::unavailable("ValueError"));
    }
    let mut bytes = Vec::with_capacity(*size as usize);
    for start in (0..*size).step_by(4 * 1024 * 1024) {
        let end = (start + 4 * 1024 * 1024).min(*size) - 1;
        let chunk = storage
            .get_range(key, start, end)
            .await
            .map_err(|_| Failure::unavailable("ClientError"))?;
        bytes.extend_from_slice(&chunk);
    }
    if format!("{:x}", Sha256::digest(&bytes)) != *hash || !bytes.starts_with(PNG) {
        return Err(Failure::unavailable("ValueError"));
    }
    let current = state(pool, ids)
        .await
        .map_err(|_| Failure::unavailable("SQLAlchemyError"))?;
    Ok(if current == evidence {
        Evidence::Image(bytes)
    } else {
        Evidence::Unavailable
    })
}
