use std::collections::HashSet;

use chrono::{DateTime, Timelike, Utc};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::{Builder, Uuid};

use super::ApiError as Error;

pub(crate) fn resource_id(operation: &str, idempotency_key: &str) -> Uuid {
    url_uuid(&format!("https://al1s.local/{operation}/{idempotency_key}"))
}

pub(crate) fn url_uuid(name: &str) -> Uuid {
    let mut hash = Sha1::new();
    hash.update(Uuid::NAMESPACE_URL.as_bytes());
    hash.update(name);
    let digest = hash.finalize();
    Builder::from_sha1_bytes(digest[..16].try_into().expect("UUIDv5 digest prefix")).into_uuid()
}

pub(crate) struct Source<'a> {
    pub event: Uuid,
    pub kind: &'a str,
    pub source_type: &'a str,
    pub id: Uuid,
    pub correlation: Uuid,
    pub occurred_at: DateTime<Utc>,
    pub payload: Value,
}

pub(crate) async fn materialize(pool: &PgPool, source: Source<'_>) -> Result<Value, Error> {
    let mut tx = pool.begin().await?;
    let occurred_at = source
        .occurred_at
        .with_nanosecond(source.occurred_at.timestamp_subsec_micros() * 1_000)
        .expect("valid PostgreSQL timestamp precision");
    sqlx::query(
        "WITH routes AS MATERIALIZED (
           SELECT r.id,r.channel_id,c.kind,r.targets,r.template_key FROM notification_routes r
             JOIN notification_channels c ON c.id=r.channel_id
           WHERE r.notification_kind=$2 AND r.enabled AND r.deleted_at IS NULL AND c.enabled AND c.deleted_at IS NULL
         ), created AS (
           INSERT INTO notification_intents (id,source_event_id,notification_kind,source_type,source_id,correlation_id,
              schema_version,payload,disposition,occurred_at,created_at)
           VALUES (gen_random_uuid(),$1,$2,$3,$4,$5,1,$6,
              CASE WHEN EXISTS(SELECT 1 FROM routes) THEN 'queued' ELSE 'no_route' END,$7,$8)
           ON CONFLICT (source_event_id) DO NOTHING RETURNING id
         )
         INSERT INTO notification_deliveries (id,intent_id,route_id,channel_id,channel_kind,targets,template_key,
             status,attempt_count,available_at,row_version,created_at)
         SELECT gen_random_uuid(),i.id,r.id,r.channel_id,r.kind,jsonb_build_array(target.key),r.template_key,'pending',0,$8,1,$8
         FROM created i CROSS JOIN routes r CROSS JOIN LATERAL (SELECT DISTINCT key FROM jsonb_array_elements_text(r.targets) AS j(key)) target",
    ).bind(source.event).bind(source.kind).bind(source.source_type).bind(source.id).bind(source.correlation)
        .bind(&source.payload).bind(occurred_at).bind(Utc::now()).execute(&mut *tx).await?;
    let (id,disposition,kind,source_type,source_id,payload,stored_at)=sqlx::query_as::<_,(Uuid,String,String,String,Uuid,Value,DateTime<Utc>)>(
        "SELECT id,disposition,notification_kind,source_type,source_id,payload,occurred_at FROM notification_intents WHERE source_event_id=$1",
    ).bind(source.event).fetch_one(&mut *tx).await?;
    if kind != source.kind
        || source_type != source.source_type
        || source_id != source.id
        || payload != source.payload
        || stored_at != occurred_at
    {
        return Err(Error::Conflict(
            "notification_source_conflict",
            "Source event already exists with different content",
        ));
    }
    tx.commit().await?;
    Ok(json!({"intent_id":id,"source_event_id":source.event,"disposition":disposition}))
}

pub(super) fn normalized_targets(targets: &[String]) -> Vec<&str> {
    let mut seen = HashSet::new();
    targets
        .iter()
        .map(|target| crate::unicode::strip(target))
        .filter(|target| !target.is_empty() && seen.insert(*target))
        .collect()
}

pub(crate) async fn test(
    pool: &PgPool,
    event: Uuid,
    channel: Uuid,
    targets: Vec<String>,
    summary: String,
    correlation: Uuid,
) -> Result<Value, Error> {
    let targets = normalized_targets(&targets);
    if !(1..=50).contains(&targets.len()) {
        return Err(Error::Invalid(
            "invalid_route_targets",
            "Test targets are invalid",
        ));
    }
    let summary = crate::unicode::strip(&summary);
    if summary.is_empty() {
        return Err(Error::Invalid(
            "invalid_test_summary",
            "Test summary is invalid",
        ));
    }
    let payload = json!({"summary":summary,"targets":targets});
    let mut tx = pool.begin().await?;
    if let Some(result) = test_replay(&mut tx, event, channel, &payload).await? {
        tx.commit().await?;
        return Ok(result);
    }
    let (kind, enabled) = sqlx::query_as::<_, (String, bool)>(
        "SELECT kind,enabled FROM notification_channels
        WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(channel)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Missing(
        "notification_channel_not_found",
        "Channel not found",
    ))?;
    if !enabled {
        return Err(Error::Conflict(
            "notification_channel_disabled",
            "Channel is disabled",
        ));
    }
    let now = Utc::now();
    let intent = Uuid::new_v4();
    let inserted=sqlx::query("INSERT INTO notification_intents (id,source_event_id,notification_kind,source_type,source_id,correlation_id,
        schema_version,payload,disposition,occurred_at,created_at) VALUES ($1,$2,'test','notification_channel',$3,$4,1,$5,'queued',$6,$6)
        ON CONFLICT (source_event_id) DO NOTHING").bind(intent).bind(event).bind(channel).bind(correlation)
        .bind(&payload).bind(now).execute(&mut *tx).await?.rows_affected();
    if inserted == 0 {
        let result = test_replay(&mut tx, event, channel, &payload)
            .await?
            .ok_or(Error::Incomplete)?;
        tx.commit().await?;
        return Ok(result);
    }
    sqlx::query("INSERT INTO notification_deliveries (id,intent_id,channel_id,channel_kind,targets,template_key,status,
        attempt_count,available_at,row_version,created_at) SELECT gen_random_uuid(),$1,$2,$3,jsonb_build_array(t.target),
        'test.v1','pending',0,$4,1,$4 FROM unnest($5::text[]) t(target)")
        .bind(intent).bind(channel).bind(kind).bind(now).bind(&targets).execute(&mut *tx).await?;
    let delivery = representative(&mut tx, intent)
        .await?
        .ok_or(Error::Incomplete)?
        .0;
    tx.commit().await?;
    Ok(json!({"intent_id":intent,"delivery_id":delivery,"replayed":false}))
}

async fn representative(
    tx: &mut Transaction<'_, Postgres>,
    intent: Uuid,
) -> Result<Option<(Uuid, Uuid, Vec<String>)>, sqlx::Error> {
    let row = sqlx::query_as::<_, (Uuid, Uuid, sqlx::types::Json<Vec<String>>)>(
        "SELECT id,channel_id,targets
        FROM notification_deliveries WHERE intent_id=$1 ORDER BY created_at,id LIMIT 1",
    )
    .bind(intent)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|(id, channel, targets)| (id, channel, targets.0)))
}

async fn test_replay(
    tx: &mut Transaction<'_, Postgres>,
    event: Uuid,
    channel: Uuid,
    payload: &Value,
) -> Result<Option<Value>, Error> {
    let existing = sqlx::query_as::<_, (Uuid, String, String, Uuid, Value)>(
        "SELECT id,notification_kind,source_type,source_id,payload
        FROM notification_intents WHERE source_event_id=$1",
    )
    .bind(event)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((intent, kind, source_type, source_id, stored)) = existing else {
        return Ok(None);
    };
    let (delivery, delivery_channel, targets) =
        representative(tx, intent).await?.ok_or(Error::Incomplete)?;
    let expected_targets = payload["targets"]
        .as_array()
        .expect("test payload includes targets");
    if kind != "test"
        || source_type != "notification_channel"
        || source_id != channel
        || delivery_channel != channel
        || &stored != payload
        || targets.iter().any(|target| {
            !expected_targets
                .iter()
                .any(|value| value == target.as_str())
        })
    {
        return Err(Error::Conflict(
            "idempotency_key_conflict",
            "Idempotency key was already used with another request",
        ));
    }
    Ok(Some(
        json!({"intent_id":intent,"delivery_id":delivery,"replayed":true}),
    ))
}
