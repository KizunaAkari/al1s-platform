use std::collections::{HashMap, HashSet};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    DirectDelivery,
    lexicon::{REVISION, Service as Lexicon},
    queue_direct,
};
use crate::{
    bot_rules::snowflake,
    notification::{ApiError as Error, enqueue::url_uuid},
    secret_cipher::SecretCipher,
};

const BODY_LIMIT: usize = 512_000;
const SOURCE_CONFLICT: Error = Error::Conflict("source_content_conflict", "Source changed");

#[derive(Deserialize)]
pub(crate) struct RuleMatch {
    rule_id: Uuid,
    rule_version: i64,
    guild_id: String,
    channel_id: String,
    message_ids: Vec<String>,
    body: String,
}

impl RuleMatch {
    pub(crate) fn valid_shape(&self) -> bool {
        self.rule_version >= 1
            && snowflake(&self.guild_id)
            && snowflake(&self.channel_id)
            && (1..=64).contains(&self.message_ids.len())
            && !self.body.is_empty()
            && (self.body.len() <= BODY_LIMIT || self.body.chars().count() <= BODY_LIMIT)
    }
}

#[derive(Serialize)]
struct NewReview<'a> {
    id: Uuid,
    message_id: &'a str,
    state: &'static str,
    body_cipher: String,
    lexicon_commit: Option<&'a str>,
}

pub(crate) async fn receive(
    pool: &PgPool,
    cipher: &SecretCipher,
    lexicon: &Lexicon,
    service: Uuid,
    input: RuleMatch,
) -> Result<Value, Error> {
    let mut seen = HashSet::new();
    if input
        .message_ids
        .iter()
        .any(|id| !snowflake(id) || !seen.insert(id))
    {
        return Err(Error::Invalid(
            "invalid_forward_source",
            "Invalid message IDs",
        ));
    }
    if input.body.len() > BODY_LIMIT {
        return Err(Error::Invalid(
            "invalid_forward_body",
            "Forward body exceeds limit",
        ));
    }
    let event = url_uuid(&format!(
        "discord-rule:{}:{}",
        input.rule_id,
        input.message_ids.join(",")
    ));
    let digest = cipher.fingerprint(&input.body);
    let review_enabled=sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM discord_forward_rules r
        JOIN discord_forward_actions a ON a.rule_id=r.id
        WHERE r.id=$1 AND r.bot_service_id=$2 AND r.row_version::bigint=$3 AND r.guild_id=$4 AND r.channel_id=$5
          AND r.enabled AND r.deleted_at IS NULL AND a.review_policy='lexicon')")
        .bind(input.rule_id).bind(service).bind(input.rule_version).bind(&input.guild_id).bind(&input.channel_id)
        .fetch_one(pool).await?;
    let classification = if review_enabled {
        lexicon.classify(pool, &input.body).await
    } else {
        None
    };
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    sqlx::query_scalar::<_,Uuid>("SELECT id FROM discord_forward_rules WHERE id=$1 AND bot_service_id=$2 AND row_version::bigint=$3
        AND guild_id=$4 AND channel_id=$5 AND enabled AND deleted_at IS NULL FOR UPDATE")
        .bind(input.rule_id).bind(service).bind(input.rule_version).bind(&input.guild_id).bind(&input.channel_id)
        .fetch_optional(&mut *tx).await?.ok_or(Error::Conflict("discord_rule_stale","Rule changed"))?;
    let actions = sqlx::query_as::<_, (Uuid, Uuid, String, String, String)>(
        "SELECT a.id,a.channel_id,a.kind,a.target,a.review_policy
        FROM discord_forward_actions a JOIN notification_channels c ON c.id=a.channel_id
        WHERE a.rule_id=$1 AND c.enabled AND c.deleted_at IS NULL ORDER BY a.position,a.id",
    )
    .bind(input.rule_id)
    .fetch_all(&mut *tx)
    .await?;
    if actions.is_empty() {
        return Err(Error::Forbidden(
            "discord_rule_no_destination",
            "No active action",
        ));
    }
    let keys: Vec<_> = actions
        .iter()
        .map(|action| {
            url_uuid(&format!("discord-rule-action:{event}:{}", action.0))
                .simple()
                .to_string()
        })
        .collect();
    // Receipt identity and source digest are immutable. Review maintenance can update its own fields concurrently.
    let existing: HashMap<_, _> = sqlx::query_as::<_, (String, String)>(
        "SELECT message_id,source_digest FROM information_message_reviews
        WHERE service_id=$1 AND message_id=ANY($2)",
    )
    .bind(service)
    .bind(&keys)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    if existing.values().any(|stored| *stored != digest) {
        return Err(SOURCE_CONFLICT);
    }
    let mut candidates = Vec::new();
    for ((action, channel, kind, target, policy), key) in actions.iter().zip(&keys) {
        if existing.contains_key(key) {
            continue;
        }
        let classification = classification.as_ref().filter(|_| policy == "lexicon");
        let state = if policy != "lexicon" {
            "approved"
        } else {
            match classification {
                Some(result) if result.matches.is_empty() => "approved",
                Some(_) => "pending",
                None => "hold",
            }
        };
        let (kind, target) = match kind.as_str() {
            "qq_private" => ("qq", format!("private:{target}")),
            "qq_group" => ("qq", format!("group:{target}")),
            "smtp" => ("smtp", target.clone()),
            _ => return Err(Error::Incomplete),
        };
        let matched = classification.map_or(&[][..], |result| result.matches.as_slice());
        let document = json!({"original":input.body,"text":input.body,"matches":matched,
            "source_message_ids":input.message_ids,"direct_action":{"action_id":action,"channel_id":channel,"kind":kind,"target":target}});
        candidates.push((
            NewReview {
                id: Uuid::new_v4(),
                message_id: key,
                state,
                body_cipher: cipher.encrypt(&document.to_string()),
                lexicon_commit: classification.map(|result| result.commit.as_str()),
            },
            document,
        ));
    }
    if candidates.is_empty() {
        tx.commit().await?;
        return Ok(json!({"id":event,"state":"accepted","actions":actions.len(),"replayed":true}));
    }
    let records: Vec<_> = candidates.iter().map(|(row, _)| row).collect();
    let inserted:Vec<Uuid>=sqlx::query_scalar("INSERT INTO information_message_reviews
        (id,service_id,message_id,source_digest,state,body_cipher,key_id,received_at,checked_at,row_version,pending_at,
         approved_at,lexicon_commit,normalization_version)
        SELECT c.id,$2,c.message_id,$3,c.state,c.body_cipher,$4,$5,$5,1,
          CASE WHEN c.state='pending' THEN $5 END,CASE WHEN c.state='approved' THEN $5 END,
          c.lexicon_commit,CASE WHEN c.lexicon_commit IS NOT NULL THEN $6 END
          FROM jsonb_to_recordset($1) c(id uuid,message_id text,state text,body_cipher text,lexicon_commit text)
        ON CONFLICT (service_id,message_id) DO NOTHING RETURNING id")
        .bind(json!(records)).bind(service).bind(&digest).bind(&cipher.key_id).bind(now).bind(REVISION)
        .fetch_all(&mut *tx).await?;
    if inserted.len() != candidates.len() {
        let differs = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM information_message_reviews
            WHERE service_id=$1 AND message_id=ANY($2) AND source_digest<>$3)",
        )
        .bind(service)
        .bind(&keys)
        .bind(&digest)
        .fetch_one(&mut *tx)
        .await?;
        if differs {
            return Err(SOURCE_CONFLICT);
        }
    }
    let inserted: HashSet<_> = inserted.into_iter().collect();
    let mut deliveries = Vec::new();
    for (row, document) in &candidates {
        if inserted.contains(&row.id) && row.state == "approved" {
            deliveries
                .push(DirectDelivery::from_document(row.id, document)?.ok_or(Error::Incomplete)?);
        }
    }
    queue_direct(&mut tx, &deliveries, now).await?;
    if !inserted.is_empty() {
        let ids: Vec<_> = inserted.iter().copied().collect();
        sqlx::query("INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,owner_module)
            SELECT gen_random_uuid(),'system','review.received','message_review',r.id,r.id,
                  jsonb_build_object('state',r.state,'row_version',r.row_version),'information'
            FROM information_message_reviews r WHERE r.id=ANY($1)")
            .bind(ids).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(
        json!({"id":event,"state":"accepted","actions":actions.len(),"replayed":inserted.is_empty()}),
    )
}
