use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgPool, Row, types::Json};
use uuid::Uuid;

pub(super) struct Delivery {
    pub id: Uuid,
    pub version: i32,
    pub attempts: i32,
    pub kind: String,
    pub notification_kind: String,
    pub targets: Vec<String>,
    pub template: String,
    pub payload: Value,
    pub settings: Value,
    pub bot: Option<Uuid>,
    pub secret: Option<String>,
    pub secret_key: Option<String>,
    pub started_at: DateTime<Utc>,
}

pub(super) enum Outcome {
    Sent(String),
    Failed {
        kind: &'static str,
        code: &'static str,
        retryable: bool,
    },
    WaitingForEvidence,
}

#[derive(Serialize)]
pub(super) struct Settlement {
    id: Uuid,
    version: i32,
    count: i32,
    disposition: &'static str,
    retryable: bool,
    error_type: Option<&'static str>,
    error_code: Option<&'static str>,
    provider: Option<String>,
    started: DateTime<Utc>,
}

impl Delivery {
    pub fn settlement(&self, outcome: Outcome) -> Settlement {
        let (disposition, retryable, error_type, error_code, provider) = match outcome {
            Outcome::Sent(provider) => ("sent", false, None, None, Some(provider)),
            Outcome::Failed {
                kind,
                code,
                retryable,
            } => ("failed", retryable, Some(kind), Some(code), None),
            Outcome::WaitingForEvidence => (
                "evidence_pending",
                true,
                None,
                Some("evidence_pending"),
                None,
            ),
        };
        Settlement {
            id: self.id,
            version: self.version,
            count: self.attempts,
            disposition,
            retryable,
            error_type,
            error_code,
            provider,
            started: self.started_at,
        }
    }
}

pub(super) async fn claim(
    pool: &PgPool,
    worker: &str,
    now: DateTime<Utc>,
) -> Result<Vec<Delivery>, sqlx::Error> {
    let rows = sqlx::query(
        "WITH eligible AS MATERIALIZED (
           SELECT d.id,d.status AS previous_status,d.attempt_count,d.available_at,d.created_at,
              CASE WHEN NOT c.enabled OR c.deleted_at IS NOT NULL THEN 'cancelled'
                   WHEN d.attempt_count>=CASE WHEN d.channel_kind='smtp' THEN 3 ELSE 5 END THEN 'dead_letter'
                   ELSE 'processing' END AS next_status
           FROM notification_deliveries d JOIN notification_channels c ON c.id=d.channel_id
           WHERE (d.status='pending' AND d.available_at<=$1) OR (d.status='processing' AND d.locked_until<=$1)
           ORDER BY d.available_at,d.created_at,d.id LIMIT 50 FOR UPDATE OF d SKIP LOCKED
         ), recovered AS (
           INSERT INTO notification_attempts (id,delivery_id,attempt_no,outcome,retryable,error_type,error_code,started_at,completed_at)
           SELECT gen_random_uuid(),id,attempt_count,'failed',true,'DeliveryOutcomeUnknown','delivery_outcome_unknown',available_at,$1
           FROM eligible WHERE previous_status='processing' AND attempt_count>0
           ON CONFLICT (delivery_id,attempt_no) DO NOTHING
         ), claimed AS (
           UPDATE notification_deliveries d SET status=e.next_status,available_at=$1,
             attempt_count=d.attempt_count+(e.next_status='processing')::int,row_version=d.row_version+1,
             locked_by=CASE WHEN e.next_status='processing' THEN $2 ELSE NULL END,
             locked_until=CASE WHEN e.next_status='processing' THEN $1+INTERVAL '30 seconds' ELSE NULL END,
             last_error_type=CASE WHEN e.previous_status='processing' THEN 'DeliveryOutcomeUnknown' ELSE d.last_error_type END,
             last_error_code=CASE WHEN e.previous_status='processing' THEN 'delivery_outcome_unknown' ELSE d.last_error_code END,
             cancelled_at=CASE WHEN e.next_status='cancelled' THEN $1 ELSE d.cancelled_at END,
             dead_lettered_at=CASE WHEN e.next_status='dead_letter' THEN $1 ELSE d.dead_lettered_at END
           FROM eligible e WHERE d.id=e.id RETURNING d.*
         )
         SELECT d.id,d.row_version,d.attempt_count,d.channel_kind,d.targets,d.template_key,
           i.notification_kind,i.payload,c.settings,c.bot_service_id,s.ciphertext,s.key_id
         FROM claimed d JOIN eligible e ON e.id=d.id JOIN notification_channels c ON c.id=d.channel_id
           JOIN notification_intents i ON i.id=d.intent_id LEFT JOIN encrypted_secrets s ON s.id=c.secret_id
         WHERE d.status='processing' ORDER BY e.available_at,e.created_at,d.id",
    ).bind(now).bind(worker).fetch_all(pool).await?;
    rows.into_iter()
        .map(|row| {
            Ok(Delivery {
                id: row.try_get("id")?,
                version: row.try_get("row_version")?,
                attempts: row.try_get("attempt_count")?,
                kind: row.try_get("channel_kind")?,
                targets: row.try_get::<Json<Vec<String>>, _>("targets")?.0,
                template: row.try_get("template_key")?,
                notification_kind: row.try_get("notification_kind")?,
                payload: row.try_get("payload")?,
                settings: row.try_get("settings")?,
                bot: row.try_get("bot_service_id")?,
                secret: row.try_get("ciphertext")?,
                secret_key: row.try_get("key_id")?,
                started_at: now,
            })
        })
        .collect()
}

pub(super) async fn renew(
    pool: &PgPool,
    items: &[Delivery],
    worker: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let ids: Vec<_> = items.iter().map(|item| item.id).collect();
    let versions: Vec<_> = items.iter().map(|item| item.version).collect();
    let updated = sqlx::query(
        "UPDATE notification_deliveries d SET locked_until=$4+INTERVAL '30 seconds'
         FROM unnest($1::uuid[],$2::int[]) expected(id,version)
         WHERE d.id=expected.id AND d.row_version=expected.version AND d.status='processing'
           AND d.locked_by=$3 AND d.locked_until>$4",
    )
    .bind(ids)
    .bind(versions)
    .bind(worker)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != items.len() as u64 {
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

pub(super) async fn settle(
    pool: &PgPool,
    rows: &[Settlement],
    worker: &str,
    now: DateTime<Utc>,
) -> Result<(usize, usize, usize, usize), sqlx::Error> {
    if rows.is_empty() {
        return Ok((0, 0, 0, 0));
    }
    let results = sqlx::query_as::<_,(String,String)>(
        "WITH results AS MATERIALIZED (
           SELECT * FROM jsonb_to_recordset($1::jsonb)
             AS r(id uuid,version int,count int,disposition text,retryable bool,error_type text,
                  error_code text,provider text,started timestamptz)
         ), next AS (
           SELECT r.*, CASE WHEN disposition='sent' THEN 'sent'
                       WHEN disposition='evidence_pending' THEN 'pending'
                       WHEN NOT retryable OR count>=CASE WHEN d.channel_kind='smtp' THEN 3 ELSE 5 END
                         THEN 'dead_letter'
                       ELSE 'pending' END AS status
           FROM results r JOIN notification_deliveries d ON d.id=r.id
           WHERE r.disposition<>'evidence_pending' OR d.channel_kind='qq'
         ), settled AS (
           UPDATE notification_deliveries d SET status=n.status,row_version=d.row_version+1,
             attempt_count=d.attempt_count-(n.disposition='evidence_pending')::int,
             available_at=CASE WHEN n.disposition='evidence_pending' THEN $3+INTERVAL '1 minute'
                          WHEN n.status='pending' OR (n.status='dead_letter' AND n.retryable AND d.channel_kind='smtp' AND n.count<5)
                            THEN $3+LEAST(900,5*(1<<LEAST(8,GREATEST(0,n.count-1))))*INTERVAL '1 second'
                          ELSE $3 END,
             locked_by=NULL,locked_until=NULL,last_error_type=n.error_type,last_error_code=n.error_code,
             provider_message_id=CASE WHEN n.disposition='evidence_pending' THEN d.provider_message_id ELSE n.provider END,
             sent_at=CASE WHEN n.status='sent' THEN $3 ELSE d.sent_at END,
             dead_lettered_at=CASE WHEN n.status='dead_letter' THEN $3 ELSE d.dead_lettered_at END
           FROM next n WHERE d.id=n.id AND d.row_version=n.version AND d.attempt_count=n.count
             AND d.status='processing' AND d.locked_by=$2 AND d.locked_until>$3
           RETURNING d.id,d.status,n.count,n.disposition,n.retryable,n.error_type,n.error_code,n.provider,n.started
         ), attempts AS (
           INSERT INTO notification_attempts (id,delivery_id,attempt_no,outcome,retryable,error_type,error_code,
             provider_message_id,started_at,completed_at)
           SELECT gen_random_uuid(),id,count,disposition,retryable,error_type,error_code,provider,started,$3
           FROM settled WHERE disposition<>'evidence_pending'
         )
         SELECT status,disposition FROM settled",
    ).bind(Json(rows)).bind(worker).bind(now).fetch_all(pool).await?;
    let mut stats = (0, 0, 0, 0);
    for (status, disposition) in results {
        match (status.as_str(), disposition.as_str()) {
            (_, "evidence_pending") => stats.3 += 1,
            ("sent", _) => stats.0 += 1,
            ("dead_letter", _) => stats.2 += 1,
            _ => stats.1 += 1,
        }
    }
    Ok(stats)
}
