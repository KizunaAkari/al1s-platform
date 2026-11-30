use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::page_cursor::time_token;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Forward,
    ConditionalSkip,
    ScriptFailure,
    StorageLow,
    TerminalAlert,
    OperationFailure,
    Test,
}

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::ConditionalSkip => "conditional_skip",
            Self::ScriptFailure => "script_failure",
            Self::StorageLow => "storage_low",
            Self::TerminalAlert => "terminal_alert",
            Self::OperationFailure => "operation_failure",
            Self::Test => "test",
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeliveryStatus {
    Pending,
    Processing,
    Sent,
    DeadLetter,
    Cancelled,
}

impl DeliveryStatus {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Processing => "processing",
            Self::Sent => "sent",
            Self::DeadLetter => "dead_letter",
            Self::Cancelled => "cancelled",
        }
    }
}

pub(crate) struct Page {
    pub before: Option<(DateTime<Utc>, Uuid)>,
    pub limit: u8,
}

async fn page(
    pool: &PgPool,
    mut sql: QueryBuilder<'_, Postgres>,
    page: Page,
    table: &'static str,
) -> Result<Value, sqlx::Error> {
    if let Some((at, id)) = page.before {
        sql.push(" AND (")
            .push(table)
            .push(".created_at,")
            .push(table)
            .push(".id)<(")
            .push_bind(at)
            .push(",")
            .push_bind(id)
            .push(")");
    }
    sql.push(" ORDER BY ")
        .push(table)
        .push(".created_at DESC,")
        .push(table)
        .push(".id DESC LIMIT ")
        .push_bind(i64::from(page.limit));
    let rows = sql
        .build_query_as::<(Uuid, DateTime<Utc>, Value)>()
        .fetch_all(pool)
        .await?;
    let next = if rows.len() == usize::from(page.limit) {
        rows.last().map(|(id, at, _)| time_token(*at, *id))
    } else {
        None
    };
    let items: Vec<_> = rows.into_iter().map(|(_, _, item)| item).collect();
    Ok(json!({"items":items,"next_cursor":next}))
}

pub(super) const CHANNEL: &str = "jsonb_build_object('channel_id',c.id,'kind',c.kind,'name',c.name,
      'enabled',c.enabled,'settings',c.settings,'secret_configured',c.secret_id IS NOT NULL,
      'bot_service_id',c.bot_service_id,'row_version',c.row_version,'created_at',c.created_at,'updated_at',c.updated_at)";

pub(crate) async fn channels(pool: &PgPool, bounds: Page) -> Result<Value, sqlx::Error> {
    let sql = QueryBuilder::new(format!(
        "SELECT c.id,c.created_at,{CHANNEL} FROM notification_channels c WHERE c.deleted_at IS NULL"
    ));
    page(pool, sql, bounds, "c").await
}

pub(super) const ROUTE: &str = "jsonb_build_object('route_id',r.id,'notification_kind',r.notification_kind,
      'channel_id',r.channel_id,'targets',r.targets,'template_key',r.template_key,'enabled',r.enabled,
      'row_version',r.row_version,'created_at',r.created_at,'updated_at',r.updated_at)";

pub(crate) async fn routes(
    pool: &PgPool,
    kind: Option<Kind>,
    bounds: Page,
) -> Result<Value, sqlx::Error> {
    let mut sql = QueryBuilder::new(format!(
        "SELECT r.id,r.created_at,{ROUTE} FROM notification_routes r WHERE r.deleted_at IS NULL"
    ));
    if let Some(kind) = kind {
        sql.push(" AND r.notification_kind=").push_bind(kind.name());
    }
    page(pool, sql, bounds, "r").await
}

const DELIVERY: &str = "jsonb_build_object('delivery_id',d.id,'intent_id',d.intent_id,
     'notification_kind',i.notification_kind,'source_type',i.source_type,'source_id',i.source_id,
     'channel_id',d.channel_id,'channel_kind',d.channel_kind,'channel_name',c.name,'targets',d.targets,
     'template_key',d.template_key,'status',d.status,'attempt_count',d.attempt_count,'available_at',d.available_at,
     'last_error_type',d.last_error_type,'last_error_code',d.last_error_code,'created_at',d.created_at,
     'sent_at',d.sent_at,'dead_lettered_at',d.dead_lettered_at,'cancelled_at',d.cancelled_at)";
const DELIVERY_TABLE: &str =
    "FROM notification_deliveries d JOIN notification_intents i ON i.id=d.intent_id
    JOIN notification_channels c ON c.id=d.channel_id";

pub(crate) async fn deliveries(
    pool: &PgPool,
    status: Option<DeliveryStatus>,
    kind: Option<Kind>,
    bounds: Page,
) -> Result<Value, sqlx::Error> {
    let mut sql = QueryBuilder::new(format!(
        "SELECT d.id,d.created_at,{DELIVERY} {DELIVERY_TABLE} WHERE true"
    ));
    if let Some(status) = status {
        sql.push(" AND d.status=").push_bind(status.name());
    }
    if let Some(kind) = kind {
        sql.push(" AND i.notification_kind=").push_bind(kind.name());
    }
    page(pool, sql, bounds, "d").await
}

pub(crate) async fn delivery(pool: &PgPool, id: Uuid) -> Result<Option<Value>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let sql = format!("SELECT {DELIVERY} {DELIVERY_TABLE} WHERE d.id=$1");
    let Some(delivery) = sqlx::query_scalar::<_, Value>(&sql)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    let attempts=sqlx::query_scalar::<_,Value>("SELECT jsonb_build_object('attempt_id',id,'attempt_no',attempt_no,
        'outcome',outcome,'retryable',retryable,'error_type',error_type,'error_code',error_code,
        'provider_message_id',provider_message_id,'started_at',started_at,'completed_at',completed_at)
        FROM notification_attempts WHERE delivery_id=$1 ORDER BY attempt_no LIMIT 100")
        .bind(id).fetch_all(&mut *conn).await?;
    Ok(Some(json!({"delivery":delivery,"attempts":attempts})))
}

pub(crate) async fn source(pool: &PgPool, event: Uuid) -> Result<Option<Value>, sqlx::Error> {
    let row=sqlx::query_as::<_,(Uuid,String,Value)>("SELECT i.id,i.disposition,d.counts
        FROM notification_intents i CROSS JOIN LATERAL (
          SELECT COALESCE(jsonb_object_agg(status,amount),'{}'::jsonb) AS counts
          FROM (SELECT status,count(*) AS amount FROM notification_deliveries WHERE intent_id=i.id GROUP BY status) s
        ) d WHERE i.source_event_id=$1").bind(event).fetch_optional(pool).await?;
    Ok(row.map(|(id, disposition, counts)| {
        let count = |status| counts[status].as_u64().unwrap_or_default();
        let total: u64 = counts
            .as_object()
            .into_iter()
            .flat_map(|value| value.values().filter_map(Value::as_u64))
            .sum();
        let status = if disposition == "no_route" {
            "no_route"
        } else if count("pending") > 0 || count("processing") > 0 {
            "processing"
        } else if total == 0 {
            "inconsistent"
        } else if count("sent") == total {
            "sent"
        } else if count("sent") > 0 {
            "partial_failure"
        } else if count("cancelled") == total {
            "cancelled"
        } else {
            "failed"
        };
        json!({"intent_id":id,"source_event_id":event,"status":status,"counts":counts})
    }))
}
