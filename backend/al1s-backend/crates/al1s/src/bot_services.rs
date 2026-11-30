pub(crate) mod config;
pub(crate) mod history;
pub(crate) mod runtime;
pub(crate) mod workers;

use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use crate::notification::{ApiError as Error, management::event};

const FIELDS:&str="jsonb_build_object('service_id',b.id,'kind',b.kind,'name',b.name,'enabled',b.enabled,
    'desired_config_version_id',b.desired_config_version_id,'applied_config_version_id',b.applied_config_version_id,
    'row_version',b.row_version,'created_at',b.created_at,'updated_at',b.updated_at)";
const MISSING: Error = Error::Missing("bot_service_not_found", "Bot service not found");
const STALE: Error = Error::Conflict("stale_bot_service", "Bot service changed concurrently");
const DISABLED: Error = Error::Conflict("bot_service_disabled", "Bot service is disabled");

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    OnebotGateway,
    DiscordBridge,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::OnebotGateway => "onebot_gateway",
            Self::DiscordBridge => "discord_bridge",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Create {
    kind: Kind,
    pub name: String,
}

pub(crate) async fn create(
    pool: &PgPool,
    id: Uuid,
    body: Create,
    correlation: Uuid,
) -> Result<Value, Error> {
    let name = crate::unicode::strip(&body.name);
    if name.is_empty() {
        return Err(Error::Invalid(
            "invalid_bot_service_name",
            "Bot service name is invalid",
        ));
    }
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let sql = format!(
        "INSERT INTO bot_services AS b (id,kind,name,enabled,row_version,created_at,updated_at)
        VALUES($1,$2,$3,true,1,$4,$4) ON CONFLICT DO NOTHING RETURNING {FIELDS}"
    );
    let created = sqlx::query_scalar::<_, Value>(&sql)
        .bind(id)
        .bind(body.kind.name())
        .bind(name)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    let service = if let Some(created) = created {
        event(
            &mut tx,
            "bot.service.created.v1",
            "bot_service",
            id,
            correlation,
            now,
            json!({"service_id":id,"kind":body.kind.name()}),
        )
        .await?;
        created
    } else {
        let sql = format!("SELECT {FIELDS} FROM bot_services b WHERE id=$1");
        sqlx::query_scalar::<_, Value>(&sql)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .filter(|value| value["kind"] == body.kind.name() && value["name"] == name)
            .ok_or(Error::Conflict(
                "bot_service_conflict",
                "Bot service or name already exists",
            ))?
    };
    tx.commit().await?;
    Ok(service)
}

pub(crate) async fn list(pool: &PgPool, after: Option<Uuid>, limit: u8) -> Result<Value, Error> {
    let mut sql = QueryBuilder::new(format!(
        "SELECT b.id,{FIELDS} FROM bot_services b WHERE deleted_at IS NULL"
    ));
    if let Some(after) = after {
        sql.push(" AND id>").push_bind(after);
    }
    sql.push(" ORDER BY id LIMIT ").push_bind(i64::from(limit));
    let rows = sql
        .build_query_as::<(Uuid, Value)>()
        .fetch_all(pool)
        .await?;
    let cursor = if rows.len() == usize::from(limit) {
        rows.last().map(|row| row.0)
    } else {
        None
    };
    let items: Vec<_> = rows.into_iter().map(|row| row.1).collect();
    Ok(json!({"items":items,"next_cursor":cursor}))
}

pub(crate) async fn get(pool: &PgPool, id: Uuid) -> Result<Value, Error> {
    let sql = format!("SELECT {FIELDS} FROM bot_services b WHERE id=$1 AND deleted_at IS NULL");
    sqlx::query_scalar(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(MISSING)
}

async fn version(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    expected: i128,
) -> Result<i32, Error> {
    let version = sqlx::query_scalar::<_, i32>(
        "SELECT row_version FROM bot_services WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(MISSING)?;
    if i128::from(version) != expected {
        return Err(STALE);
    }
    Ok(version)
}

pub(crate) async fn disable(
    pool: &PgPool,
    id: Uuid,
    expected: i128,
    correlation: Uuid,
) -> Result<Value, Error> {
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let version = version(&mut tx, id, expected).await?;
    let sql = format!(
        "UPDATE bot_services b SET enabled=false,row_version=row_version+1,updated_at=$3
        WHERE id=$1 AND row_version=$2 RETURNING {FIELDS}"
    );
    let service = sqlx::query_scalar(&sql)
        .bind(id)
        .bind(version)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(STALE)?;
    sqlx::query("UPDATE bot_worker_identities SET enabled=false,rotated_at=$2 WHERE service_id=$1 AND enabled")
        .bind(id).bind(now).execute(&mut *tx).await?;
    event(
        &mut tx,
        "bot.service.disabled.v1",
        "bot_service",
        id,
        correlation,
        now,
        json!({"service_id":id}),
    )
    .await?;
    tx.commit().await?;
    Ok(service)
}
