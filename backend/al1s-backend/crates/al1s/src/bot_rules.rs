pub(crate) mod management;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{bot_services::workers, credentials::parse};

pub const MAX_ACTIVE_RULES: usize = 500;
const RULE_FIELDS: &str = "r.id,r.bot_service_id,r.name,r.guild_id,r.channel_id,r.trigger_kind,r.trigger_text,
    r.frequency_count,r.frequency_window_seconds,r.cooldown_seconds,r.enabled,r.row_version,r.created_at";

pub(crate) fn snowflake(value: &str) -> bool {
    (17..=20).contains(&value.len())
        && !value.starts_with('0')
        && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub async fn authenticate_discord(
    pool: &PgPool,
    bearer: &str,
) -> Result<Option<Uuid>, sqlx::Error> {
    let Some((identity, secret)) = bearer.strip_prefix("Bearer ").and_then(parse) else {
        return Ok(None);
    };
    Ok(workers::authenticate(pool, identity, secret)
        .await?
        .filter(|worker| worker.kind == "discord_bridge")
        .map(|worker| worker.service))
}

pub async fn enabled(pool: &PgPool, service: Uuid) -> Result<Vec<Value>, sqlx::Error> {
    let sql = format!(
        "SELECT {RULE_FIELDS} FROM discord_forward_rules r
        WHERE bot_service_id=$1 AND enabled AND deleted_at IS NULL ORDER BY id LIMIT $2"
    );
    let rows = sqlx::query(&sql)
        .bind(service)
        .bind(MAX_ACTIVE_RULES as i64 + 1)
        .fetch_all(pool)
        .await?;
    rows.iter().map(|row| rule_json(row, json!([]))).collect()
}

fn rule_json(row: &sqlx::postgres::PgRow, actions: Value) -> Result<Value, sqlx::Error> {
    let created = row.try_get::<DateTime<Utc>, _>("created_at")?;
    Ok(json!({
        "id": row.try_get::<Uuid, _>("id")?,
        "bot_service_id": row.try_get::<Uuid, _>("bot_service_id")?,
        "name": row.try_get::<String, _>("name")?,
        "guild_id": row.try_get::<String, _>("guild_id")?,
        "channel_id": row.try_get::<String, _>("channel_id")?,
        "trigger_kind": row.try_get::<String, _>("trigger_kind")?,
        "trigger_text": row.try_get::<Option<String>, _>("trigger_text")?,
        "frequency_count": row.try_get::<Option<i32>, _>("frequency_count")?,
        "frequency_window_seconds": row.try_get::<Option<i32>, _>("frequency_window_seconds")?,
        "cooldown_seconds": row.try_get::<Option<i32>, _>("cooldown_seconds")?,
        "enabled": row.try_get::<bool, _>("enabled")?,
        "row_version": row.try_get::<i32, _>("row_version")?,
        "created_at": crate::package::time(created.fixed_offset()),
        "actions": actions,
    }))
}
