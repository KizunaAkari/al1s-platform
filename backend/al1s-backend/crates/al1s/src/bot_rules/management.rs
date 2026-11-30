use std::collections::HashMap;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, QueryBuilder, Row};
use uuid::Uuid;

use super::{MAX_ACTIVE_RULES, RULE_FIELDS, rule_json, snowflake};
use crate::{notification::ApiError as Error, unicode::strip};

const NOT_FOUND: Error = Error::Missing("discord_rule_not_found", "Rule not found");
const CHANGED: Error = Error::Conflict("discord_rule_conflict", "Rule changed");

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Trigger {
    Contains,
    Acrostic,
    Frequency,
}

impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::Acrostic => "acrostic",
            Self::Frequency => "frequency",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Destination {
    QqPrivate,
    QqGroup,
    Smtp,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Policy {
    None,
    Lexicon,
}

#[derive(Deserialize, Serialize)]
struct Action {
    channel_id: Uuid,
    kind: Destination,
    target: String,
    review_policy: Policy,
}

#[derive(Deserialize)]
pub(crate) struct Rule {
    bot_service_id: Uuid,
    name: String,
    guild_id: String,
    channel_id: String,
    trigger_kind: Trigger,
    trigger_text: Option<String>,
    frequency_count: Option<i32>,
    frequency_window_seconds: Option<i32>,
    cooldown_seconds: Option<i32>,
    #[serde(default = "enabled")]
    enabled: bool,
    actions: Vec<Action>,
}

fn enabled() -> bool {
    true
}

impl Rule {
    pub(crate) fn shape_valid(&self) -> bool {
        (1..=100).contains(&self.name.chars().count())
            && (17..=20).contains(&self.guild_id.chars().count())
            && (17..=20).contains(&self.channel_id.chars().count())
            && self
                .trigger_text
                .as_ref()
                .is_none_or(|s| s.chars().count() <= 256)
            && self.frequency_count.is_none_or(|n| (2..=64).contains(&n))
            && self
                .frequency_window_seconds
                .is_none_or(|n| (1..=3600).contains(&n))
            && self
                .cooldown_seconds
                .is_none_or(|n| (0..=3600).contains(&n))
            && (1..=20).contains(&self.actions.len())
            && self
                .actions
                .iter()
                .all(|action| (1..=320).contains(&action.target.chars().count()))
    }

    fn validate(&self) -> Result<(), Error> {
        if strip(&self.name).is_empty() {
            return Err(Error::Invalid("invalid_rule_name", "Invalid rule name"));
        }
        if !snowflake(&self.guild_id) || !snowflake(&self.channel_id) {
            return Err(Error::Invalid(
                "invalid_discord_source",
                "Invalid Discord source",
            ));
        }
        let text = self
            .trigger_text
            .as_deref()
            .filter(|text| !strip(text).is_empty());
        match self.trigger_kind {
            Trigger::Contains if text.is_none() => Err(Error::Invalid(
                "invalid_trigger_text",
                "Invalid trigger text",
            )),
            Trigger::Acrostic if text.is_none_or(|text| text.chars().count() > 64) => Err(
                Error::Invalid("invalid_acrostic", "Acrostic must have 1-64 characters"),
            ),
            Trigger::Frequency
                if self.frequency_count.is_none()
                    || self.frequency_window_seconds.is_none()
                    || self.cooldown_seconds.is_none() =>
            {
                Err(Error::Invalid(
                    "invalid_frequency",
                    "Invalid frequency window",
                ))
            }
            _ => Ok(()),
        }
    }
}

pub(crate) async fn list(
    pool: &PgPool,
    service: Uuid,
    after: Option<Uuid>,
    limit: u8,
) -> Result<Value, Error> {
    let mut sql=QueryBuilder::new(format!("WITH page AS (
        SELECT {RULE_FIELDS} FROM discord_forward_rules r WHERE r.deleted_at IS NULL AND r.bot_service_id="));
    sql.push_bind(service);
    if let Some(after) = after {
        sql.push(" AND r.id>").push_bind(after);
    }
    sql.push(" ORDER BY r.id LIMIT ")
        .push_bind(i64::from(limit));
    sql.push(") SELECT r.*,COALESCE(a.items,'[]'::jsonb) AS actions FROM page r LEFT JOIN LATERAL (
        SELECT jsonb_agg(jsonb_build_object('id',d.id,'channel_id',d.channel_id,'kind',d.kind,'target',d.target,'review_policy',d.review_policy)
                  ORDER BY d.position,d.id) AS items
          FROM discord_forward_actions d WHERE d.rule_id=r.id
      ) a ON true ORDER BY r.id");
    let rows = sql.build().fetch_all(pool).await?;
    let cursor = if rows.len() == usize::from(limit) {
        rows.last()
            .map(|row| row.try_get::<Uuid, _>("id"))
            .transpose()?
    } else {
        None
    };
    let items = rows
        .iter()
        .map(|row| rule_json(row, row.try_get("actions")?))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"items":items,"next_cursor":cursor}))
}

fn destination_is_valid(action: &Action) -> bool {
    if action.kind == Destination::Smtp {
        let Some((user, domain)) = action.target.split_once('@') else {
            return false;
        };
        !user.is_empty()
            && !domain.contains('@')
            && domain
                .rsplit_once('.')
                .is_some_and(|(label, suffix)| !label.is_empty() && !suffix.is_empty())
            && !action
                .target
                .chars()
                .any(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
    } else {
        (5..=12).contains(&action.target.len())
            && !action.target.starts_with('0')
            && action.target.bytes().all(|c| c.is_ascii_digit())
    }
}

pub(crate) async fn save(
    pool: &PgPool,
    rule: Rule,
    update: Option<(Uuid, i128)>,
) -> Result<Value, Error> {
    rule.validate()?;
    let mut tx = pool.begin().await?;
    sqlx::query_scalar::<_,Uuid>("SELECT id FROM bot_services WHERE id=$1 AND kind='discord_bridge' AND deleted_at IS NULL FOR UPDATE")
        .bind(rule.bot_service_id).fetch_optional(&mut *tx).await?
        .ok_or(Error::Missing("discord_bot_not_found","Discord Bot not found"))?;
    let channel_ids: Vec<_> = rule.actions.iter().map(|a| a.channel_id).collect();
    let channels: HashMap<_, _> = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id,kind FROM notification_channels
        WHERE id=ANY($1) AND enabled AND deleted_at IS NULL ORDER BY id FOR SHARE",
    )
    .bind(&channel_ids)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    for action in &rule.actions {
        let kind = if action.kind == Destination::Smtp {
            "smtp"
        } else {
            "qq"
        };
        if !channels
            .get(&action.channel_id)
            .is_some_and(|current| current == kind)
        {
            return Err(Error::Invalid(
                "invalid_action_channel",
                "Unavailable destination channel",
            ));
        }
        if !destination_is_valid(action) {
            return Err(Error::Invalid(
                "invalid_action_target",
                "Invalid destination",
            ));
        }
        if (action.kind == Destination::QqGroup && action.review_policy != Policy::Lexicon)
            || (action.kind == Destination::Smtp && action.review_policy != Policy::None)
        {
            return Err(Error::Invalid(
                "invalid_action_policy",
                "Invalid review policy",
            ));
        }
    }
    let (id, was_enabled) = if let Some((id, expected)) = update {
        let (version, enabled) = sqlx::query_as::<_, (i32, bool)>(
            "SELECT row_version,enabled FROM discord_forward_rules
            WHERE id=$1 AND bot_service_id=$2 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(id)
        .bind(rule.bot_service_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(NOT_FOUND)?;
        if i128::from(version) != expected {
            return Err(CHANGED);
        }
        (id, enabled)
    } else {
        (Uuid::new_v4(), false)
    };
    if rule.enabled && !was_enabled {
        let count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM discord_forward_rules
            WHERE bot_service_id=$1 AND enabled AND deleted_at IS NULL",
        )
        .bind(rule.bot_service_id)
        .fetch_one(&mut *tx)
        .await?;
        if count >= MAX_ACTIVE_RULES as i64 {
            return Err(Error::Conflict(
                "discord_rule_limit",
                "Too many enabled rules",
            ));
        }
    }
    let sql = if update.is_some() {
        format!("UPDATE discord_forward_rules r SET name=$3,guild_id=$4,channel_id=$5,trigger_kind=$6,trigger_text=$7,
            frequency_count=$8,frequency_window_seconds=$9,cooldown_seconds=$10,enabled=$11,row_version=r.row_version+1,updated_at=$12
            WHERE r.id=$1 AND r.bot_service_id=$2 RETURNING {RULE_FIELDS}")
    } else {
        format!("INSERT INTO discord_forward_rules AS r(id,bot_service_id,name,guild_id,channel_id,trigger_kind,trigger_text,
            frequency_count,frequency_window_seconds,cooldown_seconds,enabled,created_at,updated_at,row_version)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$12,1) RETURNING {RULE_FIELDS}")
    };
    let row = sqlx::query(&sql)
        .bind(id)
        .bind(rule.bot_service_id)
        .bind(strip(&rule.name))
        .bind(rule.guild_id)
        .bind(rule.channel_id)
        .bind(rule.trigger_kind.name())
        .bind(rule.trigger_text)
        .bind(rule.frequency_count)
        .bind(rule.frequency_window_seconds)
        .bind(rule.cooldown_seconds)
        .bind(rule.enabled)
        .bind(Utc::now())
        .fetch_one(&mut *tx)
        .await?;
    if update.is_some() {
        sqlx::query("DELETE FROM discord_forward_actions WHERE rule_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    let actions: Vec<_> = rule
        .actions
        .into_iter()
        .enumerate()
        .map(|(index, mut action)| {
            action.target = strip(&action.target).to_owned();
            let mut value = json!(action);
            value["id"] = json!(Uuid::new_v4());
            value["position"] = json!(index);
            value
        })
        .collect();
    sqlx::query("INSERT INTO discord_forward_actions (id,rule_id,channel_id,kind,target,review_policy,position)
        SELECT id,$2,channel_id,kind,target,review_policy,position
        FROM jsonb_to_recordset($1) a(id uuid,channel_id uuid,kind text,target text,review_policy text,position int)")
        .bind(json!(actions)).bind(id).execute(&mut *tx).await?;
    let values: Vec<_> = actions
        .into_iter()
        .map(|mut action| {
            if let Some(fields) = action.as_object_mut() {
                fields.remove("position");
            }
            action
        })
        .collect();
    let response = rule_json(&row, json!(values))?;
    tx.commit().await?;
    Ok(response)
}

pub(crate) async fn delete(pool: &PgPool, id: Uuid, expected: i128) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    let version=sqlx::query_scalar::<_,i32>("SELECT row_version FROM discord_forward_rules WHERE id=$1 AND deleted_at IS NULL FOR UPDATE")
        .bind(id).fetch_optional(&mut *tx).await?.ok_or(NOT_FOUND)?;
    if i128::from(version) != expected {
        return Err(CHANGED);
    }
    sqlx::query("UPDATE discord_forward_rules SET enabled=false,deleted_at=$2,updated_at=$2,row_version=row_version+1 WHERE id=$1")
        .bind(id).bind(Utc::now()).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}
