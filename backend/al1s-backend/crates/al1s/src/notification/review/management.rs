use std::collections::{HashMap, HashSet};

use chrono::Utc;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use super::{
    queries::{FIELDS, Review, State, document},
    queue,
};
use crate::{notification::ApiError as Error, secret_cipher::SecretCipher};

#[derive(Deserialize)]
pub(crate) struct Approve {
    pub row_version: i64,
    pub text: Option<String>,
}

pub(crate) async fn approve(
    pool: &PgPool,
    cipher: &SecretCipher,
    id: Uuid,
    body: Approve,
) -> Result<Value, Error> {
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let sql = format!(
        "SELECT {FIELDS},body_cipher,key_id FROM information_message_reviews WHERE id=$1 AND deleted_at IS NULL FOR UPDATE"
    );
    let row = sqlx::query(&sql)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Missing("review_not_found", "Review not found"))?;
    let mut review = Review::load(&row)?;
    if i64::from(review.row_version) != body.row_version
        || review.state != State::Pending
        || review.expired(now)?
    {
        return Err(Error::Conflict(
            "review_not_approvable",
            "Review changed or expired",
        ));
    }
    let mut document = document(&row, cipher)?;
    if !document["direct_action"].is_object() {
        return Err(Error::Conflict(
            "legacy_forward_retired",
            "Legacy forwarding review cannot be approved",
        ));
    }
    if let Some(text) = body.text {
        document["text"] = json!(text);
    }
    review.row_version = sqlx::query_scalar::<_, i32>(
        "UPDATE information_message_reviews SET state='approved',approved_at=$2,
        body_cipher=$3,key_id=$4,row_version=row_version+1 WHERE id=$1 RETURNING row_version",
    )
    .bind(id)
    .bind(now)
    .bind(cipher.encrypt(&document.to_string()))
    .bind(&cipher.key_id)
    .fetch_one(&mut *tx)
    .await?;
    review.state = State::Approved;
    review.approved = Some(now);
    review.intent = Some(queue(&mut tx, id, &document, now).await?);
    audit(
        &mut tx,
        "review.approved",
        &[json!({"id":id,"state":"approved","row_version":review.row_version})],
    )
    .await?;
    tx.commit().await?;
    Ok(review.summary())
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BatchAction {
    Reject,
    Delete,
}

#[derive(Deserialize)]
pub(crate) struct Batch {
    pub ids: Vec<Uuid>,
    action: BatchAction,
}

pub(crate) async fn batch(
    pool: &PgPool,
    cipher: &SecretCipher,
    body: Batch,
) -> Result<Value, Error> {
    let now = Utc::now();
    let mut seen = HashSet::new();
    let ids: Vec<_> = body.ids.into_iter().filter(|id| seen.insert(*id)).collect();
    let mut tx = pool.begin().await?;
    let sql=format!("SELECT {FIELDS},body_cipher,key_id,deleted_at IS NOT NULL AS deleted FROM information_message_reviews
        WHERE id=ANY($1) ORDER BY id FOR UPDATE");
    let rows = sqlx::query(&sql).bind(&ids).fetch_all(&mut *tx).await?;
    let mut accepted = HashMap::new();
    let mut changes = Vec::new();
    let mut deletions = Vec::new();
    for row in rows {
        let review = Review::load(&row)?;
        let (state, version) = match body.action {
            BatchAction::Reject => {
                if !matches!(review.state, State::Pending | State::Rejected)
                    || row.try_get::<bool, _>("deleted")?
                    || review.expired(now)?
                {
                    continue;
                }
                if review.state == State::Rejected {
                    (State::Rejected, review.row_version)
                } else {
                    let retained = if row
                        .try_get::<Option<&str>, _>("body_cipher")?
                        .is_some_and(|value| !value.is_empty())
                    {
                        let source = document(&row, cipher)?;
                        let contents: Map<_, _> = ["original", "text"]
                            .into_iter()
                            .filter_map(|key| {
                                source.get(key).map(|value| (key.to_owned(), value.clone()))
                            })
                            .collect();
                        Some(cipher.encrypt(&Value::Object(contents).to_string()))
                    } else {
                        None
                    };
                    let key_id = retained.as_ref().map(|_| &cipher.key_id);
                    changes.push(json!({"id":review.id,"body_cipher":retained,"key_id":key_id}));
                    (State::Rejected, review.row_version + 1)
                }
            }
            BatchAction::Delete => {
                if !matches!(
                    review.state,
                    State::Rejected | State::Expired | State::Completed
                ) {
                    continue;
                }
                deletions.push(review.id);
                (review.state, review.row_version + 1)
            }
        };
        accepted.insert(
            review.id,
            json!({"id":review.id,"state":state.name(),"row_version":version}),
        );
    }
    if !changes.is_empty() {
        sqlx::query("UPDATE information_message_reviews r SET state='rejected',finalized_at=$2,body_cipher=c.body_cipher,
            key_id=c.key_id,row_version=r.row_version+1 FROM jsonb_to_recordset($1) c(id uuid,body_cipher text,key_id text) WHERE r.id=c.id")
            .bind(json!(changes)).bind(now).execute(&mut *tx).await?;
    }
    if !deletions.is_empty() {
        sqlx::query("UPDATE information_message_reviews SET deleted_at=COALESCE(deleted_at,$2),body_cipher=NULL,key_id=NULL,
            lexicon_commit=NULL,normalization_version=NULL,pending_at=NULL,approved_at=NULL,finalized_at=NULL,intent_id=NULL,
            row_version=row_version+1 WHERE id=ANY($1)").bind(deletions).bind(now).execute(&mut *tx).await?;
    }
    let action = match body.action {
        BatchAction::Reject => "review.reject",
        BatchAction::Delete => "review.delete",
    };
    let records: Vec<_> = ids
        .iter()
        .filter_map(|id| accepted.get(id).cloned())
        .collect();
    audit(&mut tx, action, &records).await?;
    tx.commit().await?;
    Ok(Value::Array(
        ids.into_iter()
            .map(|id| json!({"id":id,"accepted":accepted.contains_key(&id)}))
            .collect(),
    ))
}

async fn audit(
    tx: &mut Transaction<'_, Postgres>,
    action: &str,
    records: &[Value],
) -> Result<(), sqlx::Error> {
    if !records.is_empty() {
        sqlx::query("INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,owner_module)
          SELECT gen_random_uuid(),'system',$2,'message_review',a.id,a.id,jsonb_build_object('state',a.state,'row_version',a.row_version),'information'
          FROM jsonb_to_recordset($1) a(id uuid,state text,row_version int)")
            .bind(json!(records)).bind(action).execute(&mut **tx).await?;
    }
    Ok(())
}
