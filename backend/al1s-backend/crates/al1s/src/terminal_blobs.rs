use chrono::Utc;
use sqlx::PgPool;
use uuid::Uuid;

use crate::credentials::authenticated_identity;

pub(super) const RANGE_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone)]
pub struct TerminalBlobs {
    database: PgPool,
}

pub struct Blob {
    pub checksum: String,
    pub size_bytes: i64,
    pub media_type: String,
    pub object_key: String,
}

impl TerminalBlobs {
    pub fn new(database: PgPool) -> Self {
        Self { database }
    }

    pub async fn authenticate(&self, authorization: &str) -> Result<Option<Uuid>, sqlx::Error> {
        Ok(authenticated_identity(&self.database, authorization)
            .await?
            .map(|identity| identity.terminal_id))
    }

    pub async fn authorized(
        &self,
        terminal: Uuid,
        blob: Uuid,
    ) -> Result<Option<Blob>, sqlx::Error> {
        let row = sqlx::query_as::<_, (String, i64, String, String)>(
            "SELECT b.sha256, b.size_bytes, b.media_type, b.object_key
             FROM blob_objects b WHERE b.id = $2 AND b.status = 'ready' AND (
                 EXISTS (
                     SELECT 1 FROM task_packages p JOIN execution_snapshot_blobs r
                         ON r.snapshot_id = p.snapshot_id
                     WHERE p.terminal_id = $1 AND r.blob_id = b.id
                         AND p.status IN ('available', 'accepted')
                 ) OR EXISTS (
                     SELECT 1 FROM maa_quick_test_blobs r JOIN maa_quick_test_sessions s
                         ON s.id = r.session_id
                     WHERE s.terminal_id = $1 AND r.blob_id = b.id
                         AND s.status IN ('issued', 'claimed') AND s.expires_at > $3
                 )
             )",
        )
        .bind(terminal)
        .bind(blob)
        .bind(Utc::now())
        .fetch_optional(&self.database)
        .await?;
        Ok(
            row.map(|(checksum, size_bytes, media_type, object_key)| Blob {
                checksum,
                size_bytes,
                media_type,
                object_key,
            }),
        )
    }
}
