use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{FromRow, PgPool, Row};
use uuid::Uuid;

use super::{Catalog, records};

const PAGE_SIZE: usize = 20;
const EXECUTION_JOIN: &str = "LEFT JOIN executions e
    ON ((r.occurrence_id IS NOT NULL AND e.occurrence_id=r.occurrence_id)
     OR (r.occurrence_id IS NULL AND e.task_request_id=r.task_id))";
const USABLE: &str = "NOT r.needs_attention AND (e.result='success' OR EXISTS
    (SELECT 1 FROM lineup_annotations a WHERE a.record_id=r.id AND a.state='confirmed'))";
const FAILURE: &str = "(e.result='failure' OR e.status='timed_out')";

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Category {
    #[default]
    All,
    Usable,
    Attention,
    Failure,
}

impl Category {
    fn filter(self) -> &'static str {
        match self {
            Self::All => "true",
            Self::Usable => USABLE,
            Self::Attention => "r.needs_attention",
            Self::Failure => FAILURE,
        }
    }
}

#[derive(Serialize)]
struct Summary {
    task_id: Uuid,
    name: String,
    lifecycle_status: String,
    created_at: DateTime<Utc>,
    row_version: i32,
    retry_source_task_id: Option<Uuid>,
    terminal_id: Option<Uuid>,
    options: Value,
    summary: Metrics,
}

#[derive(Serialize)]
struct Metrics {
    total: i64,
    finished: i64,
    usable: i64,
    needs_attention: i64,
    failure: i64,
    running: i64,
}

impl FromRow<'_, sqlx::postgres::PgRow> for Summary {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        let total = row.try_get("total")?;
        Ok(Self {
            task_id: row.try_get("id")?,
            name: format!("阵容识别 · {total} 张"),
            lifecycle_status: row.try_get("lifecycle_status")?,
            created_at: row.try_get("created_at")?,
            row_version: row.try_get("row_version")?,
            retry_source_task_id: row.try_get("retry_source_task_id")?,
            terminal_id: row.try_get("requested_terminal_id")?,
            options: row.try_get("parameters")?,
            summary: Metrics {
                total,
                finished: row.try_get("finished")?,
                usable: row.try_get("usable")?,
                needs_attention: row.try_get("needs_attention")?,
                failure: row.try_get("failure")?,
                running: row.try_get("running")?,
            },
        })
    }
}

fn summary_query(scope: &str) -> String {
    format!("WITH selected AS (
         SELECT t.id,t.lifecycle_status,t.created_at,t.row_version,t.requested_terminal_id,t.parameters
         FROM task_requests t WHERE t.deleted_at IS NULL AND t.source_module IN ('lineup','lineup_batch')
         AND {scope}
     ) SELECT t.*,b.retry_source_task_id,c.* FROM selected t
       LEFT JOIN lineup_batches b ON b.task_id=t.id
       JOIN LATERAL (
         SELECT count(*) AS total,
           count(*) FILTER (WHERE e.status IN ('ended','cancelled','timed_out') OR o.status='cancelled'
                             OR t.lifecycle_status='cancelled') AS finished,
           count(*) FILTER (WHERE {USABLE}) AS usable,
           count(*) FILTER (WHERE r.needs_attention) AS needs_attention,
           count(*) FILTER (WHERE {FAILURE}) AS failure,
           count(*) FILTER (WHERE e.status='running') AS running
         FROM lineup_recognitions r LEFT JOIN plan_occurrences o ON o.id=r.occurrence_id
         {EXECUTION_JOIN}
         WHERE r.task_id=t.id
       ) c ON c.total>0 ORDER BY t.created_at DESC,t.id DESC")
}

pub(crate) async fn task(
    pool: &PgPool,
    catalog: &Catalog,
    task: Uuid,
    after: i32,
    category: Category,
) -> Result<Option<Value>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let Some(summary) = sqlx::query_as::<_, Summary>(&summary_query("t.id=$1"))
        .bind(task)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    let columns = records::COLUMNS;
    let filter = category.filter();
    let query = format!(
        "SELECT {columns}, COALESCE(o.ordinal,1) AS ordinal
        FROM lineup_recognitions r LEFT JOIN plan_occurrences o ON o.id=r.occurrence_id
        {EXECUTION_JOIN}
        WHERE r.task_id=$1 AND COALESCE(o.ordinal,1)>$2 AND ({filter})
        ORDER BY ordinal,r.id LIMIT $3"
    );
    let rows = sqlx::query(&query)
        .bind(task)
        .bind(after)
        .bind((PAGE_SIZE + 1) as i64)
        .fetch_all(&mut *conn)
        .await?;
    let mut items = Vec::with_capacity(PAGE_SIZE);
    let mut ordinals = Vec::with_capacity(PAGE_SIZE);
    for row in rows.iter().take(PAGE_SIZE) {
        items.push(records::Record::from_row(row)?);
        ordinals.push(row.try_get::<i32, _>("ordinal")?);
    }
    let next = (rows.len() > PAGE_SIZE).then(|| ordinals[PAGE_SIZE - 1]);
    let mut details = records::project(&mut conn, catalog, items).await?;
    for (detail, ordinal) in details.iter_mut().zip(ordinals) {
        detail["ordinal"] = json!(ordinal);
    }
    let mut response = json!(summary);
    response["items"] = json!(details);
    response["next_cursor"] = json!(next);
    Ok(Some(response))
}

pub(crate) async fn annotation_tasks(
    pool: &PgPool,
    before: Option<Uuid>,
) -> Result<Value, sqlx::Error> {
    let query = summary_query("($1::uuid IS NULL OR (t.created_at,t.id)<
        (SELECT anchor.created_at,anchor.id FROM task_requests anchor WHERE anchor.id=$1))
        AND EXISTS (SELECT 1 FROM lineup_recognitions pending WHERE pending.task_id=t.id AND pending.needs_attention)
        ORDER BY t.created_at DESC,t.id DESC LIMIT $2");
    let mut summaries = sqlx::query_as::<_, Summary>(&query)
        .bind(before)
        .bind((PAGE_SIZE + 1) as i64)
        .fetch_all(pool)
        .await?;
    let next = (summaries.len() > PAGE_SIZE).then(|| summaries[PAGE_SIZE - 1].task_id);
    summaries.truncate(PAGE_SIZE);
    Ok(json!({"items":summaries,"next_cursor":next}))
}
