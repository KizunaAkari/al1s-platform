use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, QueryBuilder};
use uuid::Uuid;

use super::{Error, MISSING};
use crate::page_cursor::time_token;

pub(super) const HEALTH:&str="jsonb_build_object('report_id',h.id,'receipt_event_id',h.receipt_event_id,'service_id',h.service_id,
    'identity_id',h.identity_id,'config_version_id',h.config_version_id,'status',h.status,'diagnostics',h.diagnostics,'reported_at',h.reported_at)";
pub(super) const APPLICATION:&str="jsonb_build_object('application_id',h.id,'service_id',h.service_id,'config_version_id',h.config_version_id,
    'status',h.status,'worker_instance_id',h.worker_instance_id,'error_code',h.error_code,'error_summary',h.error_summary,
    'requested_at',h.requested_at,'completed_at',h.completed_at,'row_version',h.row_version)";
pub(super) const CONFIGURATION:&str="jsonb_build_object('config_version_id',v.id,'service_id',v.service_id,'version_no',v.version_no,
    'settings',v.settings,'secret_configured',v.secret_id IS NOT NULL,'onebot_service_id',v.onebot_service_id,
    'config_hash',v.config_hash,'created_at',v.created_at)";

pub(crate) async fn configuration(pool: &PgPool, service: Uuid, id: Uuid) -> Result<Value, Error> {
    let sql=format!("SELECT (SELECT {CONFIGURATION} FROM bot_config_versions v WHERE v.id=$2 AND v.service_id=b.id)
         FROM bot_services b WHERE b.id=$1 AND b.deleted_at IS NULL");
    let row = sqlx::query_scalar::<_, Option<Value>>(&sql)
        .bind(service)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(MISSING)?;
    row.ok_or(Error::Missing(
        "bot_config_not_found",
        "Bot config version not found",
    ))
}

pub(crate) enum History {
    Applications,
    Health,
}

pub(crate) async fn list(
    pool: &PgPool,
    service: Uuid,
    history: History,
    before: Option<(DateTime<Utc>, Uuid)>,
    limit: u8,
) -> Result<Value, Error> {
    let (fields, table, stamp) = match history {
        History::Applications => (APPLICATION, "bot_config_applications", "requested_at"),
        History::Health => (HEALTH, "bot_health_reports", "reported_at"),
    };
    let mut sql = QueryBuilder::new(format!(
        "SELECT COALESCE(jsonb_agg(p.value ORDER BY p.at DESC,p.id DESC) FILTER(WHERE p.id IS NOT NULL),'[]'::jsonb),
        (array_agg(p.at ORDER BY p.at,p.id) FILTER(WHERE p.id IS NOT NULL))[1],
        (array_agg(p.id ORDER BY p.at,p.id) FILTER(WHERE p.id IS NOT NULL))[1]
        FROM bot_services b LEFT JOIN LATERAL (
          SELECT h.id,h.{stamp} AS at,{fields} AS value FROM {table} h WHERE h.service_id=b.id"
    ));
    if let Some((at, id)) = before {
        sql.push(" AND (h.")
            .push(stamp)
            .push(",h.id)<(")
            .push_bind(at)
            .push(",")
            .push_bind(id)
            .push(")");
    }
    sql.push(" ORDER BY h.")
        .push(stamp)
        .push(" DESC,h.id DESC LIMIT ")
        .push_bind(i64::from(limit))
        .push(") p ON true WHERE b.deleted_at IS NULL AND b.id=")
        .push_bind(service)
        .push(" GROUP BY b.id");
    let (items, last, id) = sql
        .build_query_as::<(Value, Option<DateTime<Utc>>, Option<Uuid>)>()
        .fetch_optional(pool)
        .await?
        .ok_or(MISSING)?;
    let cursor = if items
        .as_array()
        .is_some_and(|values| values.len() == usize::from(limit))
    {
        last.zip(id).map(|(at, id)| time_token(at, id))
    } else {
        None
    };
    Ok(json!({"items":items,"next_cursor":cursor}))
}

pub(super) async fn health_receipt(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    receipt: Uuid,
) -> Result<Option<(Uuid, Value)>, sqlx::Error> {
    let sql =
        format!("SELECT h.service_id,{HEALTH} FROM bot_health_reports h WHERE receipt_event_id=$1");
    sqlx::query_as(&sql)
        .bind(receipt)
        .fetch_optional(&mut **tx)
        .await
}
