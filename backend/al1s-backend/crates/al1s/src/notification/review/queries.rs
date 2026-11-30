use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, QueryBuilder, Row, postgres::PgRow};
use uuid::Uuid;

use crate::{
    notification::{ApiError, queries::Page},
    package::time,
    page_cursor::time_token,
    secret_cipher::SecretCipher,
};

pub(super) const FIELDS: &str =
    "id,service_id,message_id,state,received_at,row_version,lexicon_commit,intent_id,
    pending_at,approved_at,finalized_at,normalization_version";

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Hold,
    Pending,
    Approved,
    Rejected,
    Expired,
    Completed,
}

impl State {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::Completed => "completed",
        }
    }
}

pub(super) struct Review {
    pub(super) id: Uuid,
    service: Uuid,
    message: String,
    pub(super) state: State,
    received: DateTime<Utc>,
    pub(super) row_version: i32,
    commit: Option<String>,
    pub(super) intent: Option<Uuid>,
    pending: Option<DateTime<Utc>>,
    pub(super) approved: Option<DateTime<Utc>>,
    finalized: Option<DateTime<Utc>>,
    normalization: Option<String>,
}

impl Review {
    pub(super) fn load(row: &PgRow) -> Result<Self, ApiError> {
        let state = match row.try_get::<&str, _>("state")? {
            "hold" => State::Hold,
            "pending" => State::Pending,
            "approved" => State::Approved,
            "rejected" => State::Rejected,
            "expired" => State::Expired,
            "completed" => State::Completed,
            _ => return Err(ApiError::Incomplete),
        };
        Ok(Self {
            id: row.try_get("id")?,
            service: row.try_get("service_id")?,
            message: row.try_get("message_id")?,
            state,
            received: row.try_get("received_at")?,
            row_version: row.try_get("row_version")?,
            commit: row.try_get("lexicon_commit")?,
            intent: row.try_get("intent_id")?,
            pending: row.try_get("pending_at")?,
            approved: row.try_get("approved_at")?,
            finalized: row.try_get("finalized_at")?,
            normalization: row.try_get("normalization_version")?,
        })
    }

    pub(super) fn summary(&self) -> Value {
        let stamp = |value: DateTime<Utc>| time(value.fixed_offset());
        let failure = if self.state == State::Rejected {
            Some(if self.pending.is_some() {
                "manual_rejection"
            } else {
                "source_not_allowed"
            })
        } else {
            None
        };
        json!({"id":self.id,"service_id":self.service,"message_id":self.message,"state":self.state.name(),
            "received_at":stamp(self.received),"row_version":self.row_version,"lexicon_commit":self.commit,
            "intent_id":self.intent,"pending_at":self.pending.map(stamp),"approved_at":self.approved.map(stamp),
            "finalized_at":self.finalized.map(stamp),"normalization_version":self.normalization,"failure_reason":failure})
    }

    pub(super) fn expired(&self, now: DateTime<Utc>) -> Result<bool, ApiError> {
        let (start, retention) = match self.state {
            State::Hold => (self.received, 7),
            State::Pending => (self.pending.ok_or(ApiError::Incomplete)?, 7),
            State::Approved => (self.approved.ok_or(ApiError::Incomplete)?, 7),
            _ => {
                let Some(finalized) = self.finalized else {
                    return Ok(false);
                };
                (finalized, 30)
            }
        };
        Ok(now - start >= TimeDelta::days(retention))
    }
}

pub(crate) async fn list(
    pool: &PgPool,
    state: Option<State>,
    bounds: Page,
) -> Result<Value, ApiError> {
    let mut sql = QueryBuilder::new(format!(
        "SELECT {FIELDS} FROM information_message_reviews WHERE deleted_at IS NULL"
    ));
    if let Some(state) = state {
        sql.push(" AND state=").push_bind(state.name());
    }
    if let Some((at, id)) = bounds.before {
        sql.push(" AND (received_at,id)<(")
            .push_bind(at)
            .push(",")
            .push_bind(id)
            .push(")");
    }
    sql.push(" ORDER BY received_at DESC,id DESC LIMIT ")
        .push_bind(i64::from(bounds.limit));
    let rows = sql.build().fetch_all(pool).await?;
    let reviews = rows
        .iter()
        .map(Review::load)
        .collect::<Result<Vec<_>, _>>()?;
    let cursor = if reviews.len() == usize::from(bounds.limit) {
        reviews
            .last()
            .map(|item| time_token(item.received, item.id))
    } else {
        None
    };
    let items: Vec<_> = reviews.iter().map(Review::summary).collect();
    Ok(json!({"items":items,"next_cursor":cursor}))
}

pub(crate) async fn detail(
    pool: &PgPool,
    cipher: &SecretCipher,
    id: Uuid,
) -> Result<Value, ApiError> {
    let sql = format!(
        "SELECT {FIELDS},body_cipher,key_id FROM information_message_reviews WHERE id=$1 AND deleted_at IS NULL"
    );
    let row = sqlx::query(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(ApiError::Missing("review_not_found", "Review not found"))?;
    let review = Review::load(&row)?;
    let mut details = review.summary();
    if review.expired(Utc::now())? {
        details["body_available"] = json!(false);
        return Ok(details);
    }
    let encrypted = row
        .try_get::<Option<&str>, _>("body_cipher")?
        .filter(|value| !value.is_empty());
    details["body_available"] = json!(encrypted.is_some());
    let document = if encrypted.is_some() {
        document(&row, cipher)?
    } else {
        Value::Null
    };
    details["document"] = document;
    Ok(details)
}

pub(super) fn document(row: &PgRow, cipher: &SecretCipher) -> Result<Value, ApiError> {
    const UNAVAILABLE: ApiError = ApiError::Gone("review_body_deleted", "Body unavailable");
    let encrypted = row
        .try_get::<Option<&str>, _>("body_cipher")?
        .filter(|value| !value.is_empty())
        .ok_or(UNAVAILABLE)?;
    let key = row
        .try_get::<Option<&str>, _>("key_id")?
        .filter(|value| !value.is_empty())
        .ok_or(UNAVAILABLE)?;
    let decoded = cipher
        .decrypt(encrypted, key)
        .map_err(|_| ApiError::Incomplete)?;
    let document: Value = serde_json::from_str(&decoded).map_err(|_| ApiError::Incomplete)?;
    if !document.is_object() {
        return Err(ApiError::Incomplete);
    }
    Ok(document)
}
