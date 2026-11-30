pub(crate) mod ingress;
pub(crate) mod lexicon;
pub(crate) mod management;
pub(crate) mod queries;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::Failure;
use crate::secret_cipher::SecretCipher;

pub(super) async fn sending_body(
    pool: &PgPool,
    cipher: &SecretCipher,
    id: Uuid,
) -> Result<String, Failure> {
    let (state, approved, body, key) = sqlx::query_as::<
        _,
        (
            String,
            Option<DateTime<Utc>>,
            Option<String>,
            Option<String>,
        ),
    >(
        "SELECT state,approved_at,body_cipher,key_id FROM information_message_reviews
         WHERE id=$1 AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|_| Failure::unavailable("SQLAlchemyError"))?
    .ok_or_else(|| Failure::unavailable("NotificationDomainError"))?;
    if state != "approved" {
        return Err(Failure::adapter("review_not_sendable", false));
    }
    let approved = approved.ok_or_else(|| Failure::unavailable("ValueError"))?;
    if Utc::now() >= approved + TimeDelta::days(7) {
        return Err(Failure::adapter("review_not_sendable", false));
    }
    let (Some(body), Some(key)) = (body, key) else {
        return Err(Failure::unavailable("NotificationDomainError"));
    };
    let doc = cipher
        .decrypt(&body, &key)
        .map_err(|_| Failure::unavailable("SecretUnavailableError"))?;
    let document =
        serde_json::from_str::<Value>(&doc).map_err(|_| Failure::unavailable("JSONDecodeError"))?;
    document["text"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Failure::unavailable("ValueError"))
}

type Held = (Uuid, i32, Option<String>, Option<String>);

async fn maintain(pool: &PgPool) -> Result<Vec<Held>, sqlx::Error> {
    sqlx::query_as::<_,Held>(
        "WITH chosen AS MATERIALIZED (
           SELECT id,state,intent_id,received_at,pending_at,approved_at,finalized_at
             FROM information_message_reviews WHERE deleted_at IS NULL
             ORDER BY checked_at,id LIMIT 50 FOR UPDATE SKIP LOCKED
         ), decisions AS MATERIALIZED (
           SELECT c.id,c.intent_id,
             CASE WHEN (CASE c.state WHEN 'hold' THEN c.received_at
                                  WHEN 'pending' THEN c.pending_at WHEN 'approved' THEN c.approved_at END) + INTERVAL '7 days'<=$1
                    THEN 'expired'
                  WHEN c.state='approved' AND NOT EXISTS(
                     SELECT 1 FROM notification_deliveries d WHERE d.intent_id=c.intent_id AND d.status IN ('pending','processing'))
                    THEN 'completed'
                  WHEN c.state IN ('rejected','expired','completed') AND c.finalized_at+INTERVAL '30 days'<=$1
                    THEN 'erase' END AS action
           FROM chosen c
         ), cancelled AS (
           UPDATE notification_deliveries d SET status='cancelled',cancelled_at=$1,locked_by=NULL,
             locked_until=NULL,row_version=d.row_version+1,last_error_code='review_expired',last_error_type='review_policy'
           FROM decisions c WHERE c.action='expired' AND c.intent_id=d.intent_id AND d.status IN ('pending','processing')
         ), updated AS (
           UPDATE information_message_reviews r SET checked_at=$1,
             state=CASE WHEN c.action IN ('expired','completed') THEN c.action ELSE r.state END,
             body_cipher=CASE WHEN c.action IS NOT NULL THEN NULL ELSE r.body_cipher END,
             key_id=CASE WHEN c.action IS NOT NULL THEN NULL ELSE r.key_id END,
             deleted_at=CASE WHEN c.action='erase' THEN $1 ELSE r.deleted_at END,
             finalized_at=CASE WHEN c.action='erase' THEN NULL WHEN c.action IS NOT NULL THEN $1 ELSE r.finalized_at END,
             pending_at=CASE WHEN c.action='erase' THEN NULL ELSE r.pending_at END,
             approved_at=CASE WHEN c.action='erase' THEN NULL ELSE r.approved_at END,
             intent_id=CASE WHEN c.action='erase' THEN NULL ELSE r.intent_id END,
             lexicon_commit=CASE WHEN c.action='erase' THEN NULL ELSE r.lexicon_commit END,
             normalization_version=CASE WHEN c.action='erase' THEN NULL ELSE r.normalization_version END,
             row_version=r.row_version+(c.action IS NOT NULL)::int
           FROM decisions c WHERE r.id=c.id
           RETURNING r.id,r.state,r.row_version,r.body_cipher,r.key_id,c.action
         ), audited AS (
           INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,owner_module)
             SELECT gen_random_uuid(),'system','review.maintained','message_review',id,id,
             jsonb_build_object('state',state,'row_version',row_version),'information'
             FROM updated WHERE action IS NOT NULL
         )
         SELECT id,row_version,body_cipher,key_id FROM updated WHERE state='hold'",
    ).bind(Utc::now()).fetch_all(pool).await
}

#[derive(Default)]
pub(super) struct Maintenance {
    lexicon: lexicon::Engine,
}

impl Maintenance {
    pub async fn run(&mut self, pool: &PgPool, cipher: &SecretCipher) -> Result<(), sqlx::Error> {
        let held = maintain(pool).await?;
        if held.is_empty() || self.lexicon.prepare(pool).await.is_err() {
            return Ok(());
        }
        let Some(lexicon) = &self.lexicon.cache else {
            return Ok(());
        };
        let mut drafts = held
            .into_iter()
            .filter_map(|(id, version, body, key)| {
                let body = cipher.decrypt(body.as_deref()?, key.as_deref()?).ok()?;
                let doc = serde_json::from_str::<Value>(&body).ok()?;
                let text = doc["original"].as_str()?;
                if text.contains('\0') {
                    return None;
                }
                Some((id, version, text.to_owned(), doc))
            })
            .collect::<Vec<_>>();
        if drafts.is_empty() {
            return Ok(());
        }
        let texts = drafts
            .iter()
            .map(|(_, _, text, _)| text.as_str())
            .collect::<Vec<_>>();
        let Ok(normalized) = self.lexicon.normalize(&texts).await else {
            return Ok(());
        };
        let now = Utc::now();
        let mut tx = pool.begin().await?;
        for (draft, text) in drafts.iter_mut().zip(normalized) {
            let (id, version, _, doc) = draft;
            let matches = lexicon.matches(&text);
            let state = if matches.is_empty() {
                "approved"
            } else {
                "pending"
            };
            doc["matches"] = json!(matches);
            let encrypted = cipher.encrypt(&doc.to_string());
            let changed=sqlx::query(
                "UPDATE information_message_reviews SET state=$3,body_cipher=$4,key_id=$5,lexicon_commit=$6,
                    normalization_version=$7,
                    pending_at=CASE WHEN $3='pending' THEN $8 ELSE pending_at END,
                    approved_at=CASE WHEN $3='approved' THEN $8 ELSE approved_at END,row_version=row_version+1
                 WHERE id=$1 AND row_version=$2 AND state='hold' AND deleted_at IS NULL
                   AND received_at+INTERVAL '7 days'>$8",
            ).bind(*id).bind(*version).bind(state).bind(encrypted).bind(&cipher.key_id)
             .bind(&lexicon.commit).bind(lexicon::REVISION).bind(now).execute(&mut *tx).await?;
            if changed.rows_affected() != 1 {
                continue;
            }
            sqlx::query(
                "INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,owner_module)
                 VALUES (gen_random_uuid(),'system','review.maintained','message_review',$1,$1,
                      jsonb_build_object('state',$2::text,'row_version',$3::int),'information')",
            ).bind(*id).bind(state).bind(*version+1).execute(&mut *tx).await?;
            if state == "approved" {
                queue(&mut tx, *id, doc, now).await?;
            }
        }
        tx.commit().await
    }
}

async fn queue(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    document: &Value,
    now: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    if let Some(direct) = DirectDelivery::from_document(id, document)? {
        let intent = direct.intent;
        queue_direct(tx, &[direct], now).await?;
        return Ok(intent);
    }
    let intent = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO notification_intents (id,source_event_id,notification_kind,source_type,source_id,correlation_id,
           schema_version,payload,disposition,occurred_at,created_at)
         VALUES ($1,$2,'forward','discord',$2,$2,1,jsonb_build_object('review_id',$2::uuid),'no_route',$3,$3)",
    ).bind(intent).bind(id).bind(now).execute(&mut **tx).await?;
    sqlx::query(
        "UPDATE information_message_reviews SET intent_id=$2,state='completed',finalized_at=$3,
           body_cipher=NULL,key_id=NULL,row_version=row_version+1 WHERE id=$1",
    )
    .bind(id)
    .bind(intent)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(intent)
}

#[derive(Serialize)]
struct DirectDelivery<'a> {
    review: Uuid,
    intent: Uuid,
    channel: Uuid,
    kind: &'a str,
    target: &'a str,
}

impl<'a> DirectDelivery<'a> {
    fn from_document(review: Uuid, document: &'a Value) -> Result<Option<Self>, sqlx::Error> {
        let Some(direct) = document["direct_action"].as_object() else {
            return Ok(None);
        };
        let invalid = || sqlx::Error::Protocol("invalid sealed review action".to_owned());
        let channel = direct
            .get("channel_id")
            .and_then(Value::as_str)
            .and_then(|value| value.parse::<Uuid>().ok())
            .ok_or_else(invalid)?;
        let kind = direct
            .get("kind")
            .and_then(Value::as_str)
            .filter(|value| matches!(*value, "smtp" | "qq" | "discord"))
            .ok_or_else(invalid)?;
        let target = direct
            .get("target")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        Ok(Some(Self {
            review,
            intent: Uuid::new_v4(),
            channel,
            kind,
            target,
        }))
    }
}

async fn queue_direct(
    tx: &mut Transaction<'_, Postgres>,
    items: &[DirectDelivery<'_>],
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if items.is_empty() {
        return Ok(());
    }
    sqlx::query("WITH planned AS MATERIALIZED (
        SELECT * FROM jsonb_to_recordset($1) x(review uuid,intent uuid,channel uuid,kind text,target text)
      ), created AS (
        INSERT INTO notification_intents (id,source_event_id,notification_kind,source_type,source_id,correlation_id,
          schema_version,payload,disposition,occurred_at,created_at)
        SELECT intent,review,'forward','discord',review,review,1,jsonb_build_object('review_id',review),'queued',$2,$2
          FROM planned RETURNING id
      ), deliveries AS (
        INSERT INTO notification_deliveries (id,intent_id,channel_id,channel_kind,targets,template_key,status,
          attempt_count,available_at,row_version,created_at)
        SELECT gen_random_uuid(),p.intent,p.channel,p.kind,jsonb_build_array(p.target),'forward.v1','pending',0,$2,1,$2
          FROM planned p JOIN created c ON c.id=p.intent RETURNING intent_id
      ) UPDATE information_message_reviews r SET intent_id=p.intent FROM planned p JOIN deliveries d ON d.intent_id=p.intent
        WHERE r.id=p.review")
        .bind(json!(items)).bind(now).execute(&mut **tx).await?;
    Ok(())
}
