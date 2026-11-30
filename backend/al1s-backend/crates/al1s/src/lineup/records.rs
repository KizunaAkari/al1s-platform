use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{FromRow, PgConnection, PgPool, Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use super::{Catalog, results};

pub(super) const COLUMNS: &str = "r.id,r.name,r.width,r.height,r.catalog_version,r.created_at,
    r.task_id,r.retry_source_record_id,r.review,r.row_version";
const PAGE_SIZE: usize = 20;

pub(super) struct Record {
    id: Uuid,
    name: String,
    width: i32,
    height: i32,
    version: String,
    created_at: DateTime<Utc>,
    task: Option<Uuid>,
    retry: Option<Uuid>,
    review: Option<Value>,
    row_version: i32,
}

impl FromRow<'_, PgRow> for Record {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            width: row.try_get("width")?,
            height: row.try_get("height")?,
            version: row.try_get("catalog_version")?,
            created_at: row.try_get("created_at")?,
            task: row.try_get("task_id")?,
            retry: row.try_get("retry_source_record_id")?,
            review: row.try_get("review")?,
            row_version: row.try_get("row_version")?,
        })
    }
}

fn select(clause: &str) -> String {
    format!("SELECT {COLUMNS} FROM lineup_recognitions r {clause}")
}
type Evidence = (
    Uuid,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Value>,
    Option<String>,
    Option<Value>,
);
type Annotation = (Uuid, i32, String, i32, i32, DateTime<Utc>, Value);

pub(crate) async fn detail(
    pool: &PgPool,
    catalog: &Catalog,
    id: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    detail_in(&mut conn, catalog, id).await
}

pub(super) async fn detail_in(
    conn: &mut PgConnection,
    catalog: &Catalog,
    id: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    let sql = select("WHERE id=$1");
    let Some(record) = sqlx::query_as::<_, Record>(&sql)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    Ok(project(conn, catalog, vec![record]).await?.pop())
}

pub(crate) async fn page(
    pool: &PgPool,
    catalog: &Catalog,
    cursor: Option<Uuid>,
) -> Result<Option<Value>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let mut rows = if let Some(id) = cursor {
        let Some(stamp) = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT created_at FROM lineup_recognitions WHERE id=$1",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Ok(None);
        };
        let sql = select("WHERE (created_at,id)<($1,$2) ORDER BY created_at DESC,id DESC LIMIT $3");
        sqlx::query_as::<_, Record>(&sql)
            .bind(stamp)
            .bind(id)
            .bind((PAGE_SIZE + 1) as i64)
            .fetch_all(&mut *conn)
            .await?
    } else {
        let sql = select("ORDER BY created_at DESC,id DESC LIMIT $1");
        sqlx::query_as::<_, Record>(&sql)
            .bind((PAGE_SIZE + 1) as i64)
            .fetch_all(&mut *conn)
            .await?
    };
    let next = (rows.len() > PAGE_SIZE).then(|| rows[PAGE_SIZE - 1].id);
    rows.truncate(PAGE_SIZE);
    let items = project(&mut conn, catalog, rows).await?;
    Ok(Some(json!({"items":items,"next_cursor":next})))
}

pub(crate) async fn batch(
    pool: &PgPool,
    catalog: &Catalog,
    ids: Vec<Uuid>,
) -> Result<Value, sqlx::Error> {
    let mut seen = HashSet::with_capacity(ids.len());
    let ids: Vec<_> = ids.into_iter().filter(|id| seen.insert(*id)).collect();
    let mut conn = pool.acquire().await?;
    let sql = select("WHERE id=ANY($1)");
    let rows = sqlx::query_as::<_, Record>(&sql)
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
    let mut by_id: HashMap<_, _> = rows.into_iter().map(|row| (row.id, row)).collect();
    let mut found = Vec::with_capacity(by_id.len());
    let mut missing = Vec::new();
    for id in ids {
        match by_id.remove(&id) {
            Some(row) => found.push(row),
            None => missing.push(id),
        }
    }
    let items = project(&mut conn, catalog, found).await?;
    Ok(json!({"items":items,"missing_ids":missing}))
}

pub(crate) async fn refresh_for_attempt(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &Catalog,
    attempt: Uuid,
) -> Result<(), sqlx::Error> {
    let sql = select(
        "JOIN executions e ON ((r.occurrence_id IS NOT NULL AND e.occurrence_id=r.occurrence_id)
                         OR (r.occurrence_id IS NULL AND e.task_request_id=r.task_id))
        JOIN execution_attempts a ON a.execution_id=e.id
        WHERE a.id=$1 ORDER BY r.id FOR UPDATE OF r",
    );
    let rows = sqlx::query_as::<_, Record>(&sql)
        .bind(attempt)
        .fetch_all(&mut **tx)
        .await?;
    refresh_attention(tx, catalog, rows).await?;
    Ok(())
}

pub(super) async fn refresh_for_retry(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &Catalog,
    task: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let sql = select(
        "LEFT JOIN plan_occurrences o ON o.id=r.occurrence_id
        WHERE r.task_id=$1 ORDER BY o.ordinal NULLS FIRST,r.id FOR UPDATE OF r",
    );
    let rows = sqlx::query_as::<_, Record>(&sql)
        .bind(task)
        .fetch_all(&mut **tx)
        .await?;
    refresh_attention(tx, catalog, rows).await
}

async fn refresh_attention(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &Catalog,
    rows: Vec<Record>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
    let details = project(&mut *tx, catalog, rows).await?;
    let reasons: Vec<_> = details
        .iter()
        .map(|detail| {
            detail["attention_reason"]
                .as_str()
                .expect("projected attention reason")
        })
        .collect();
    store_attention(&mut *tx, &ids, &reasons).await?;
    Ok(ids
        .into_iter()
        .zip(reasons)
        .filter_map(|(id, reason)| (reason != "none").then_some(id))
        .collect())
}

pub(super) async fn store_attention(
    conn: &mut PgConnection,
    ids: &[Uuid],
    reasons: &[&str],
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE lineup_recognitions r SET attention_reason=u.reason, needs_attention=(u.reason<>'none')
         FROM unnest($1::uuid[],$2::text[]) AS u(id,reason)
         WHERE r.id=u.id AND (r.attention_reason,r.needs_attention) IS DISTINCT FROM (u.reason,u.reason<>'none')")
        .bind(ids).bind(reasons).execute(conn).await?;
    Ok(())
}

pub(super) async fn project(
    conn: &mut PgConnection,
    catalog: &Catalog,
    records: Vec<Record>,
) -> Result<Vec<Value>, sqlx::Error> {
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = records.iter().map(|row| row.id).collect();
    let mut evidence = sqlx::query_as::<_, Evidence>(
        "SELECT DISTINCT ON (r.id) r.id,t.lifecycle_status,e.status,a.result,a.error_code,
                 p.result_diagnostic->'lineup',o.status,t.parameters
         FROM lineup_recognitions r LEFT JOIN task_requests t ON t.id=r.task_id
         LEFT JOIN plan_occurrences o ON o.id=r.occurrence_id
         LEFT JOIN executions e ON ((r.occurrence_id IS NOT NULL AND e.occurrence_id=r.occurrence_id)
                              OR (r.occurrence_id IS NULL AND e.task_request_id=r.task_id))
         LEFT JOIN execution_attempts a ON a.execution_id=e.id
         LEFT JOIN terminal_reports p ON p.attempt_id=a.id
                AND p.report_kind='attempt_result' AND p.disposition='accepted'
         WHERE r.id=ANY($1) AND r.task_id IS NOT NULL
         ORDER BY r.id,e.created_at DESC,a.attempt_no DESC,p.received_at DESC,e.id DESC,p.report_id DESC",
    ).bind(&ids).fetch_all(&mut *conn).await?.into_iter().map(|row| (row.0,row)).collect::<HashMap<_,_>>();
    let mut labels = annotations(conn, &ids).await?;
    Ok(records.into_iter().map(|row| {
        let Record {id, name, width, height, version, created_at, task, retry, review, row_version} = row;
        let mut detail = json!({"id":id,"name":name,"width":width,"height":height,"catalog_version":version,
            "created_at":created_at,"task_id":task,"retry_source_record_id":retry,"review":review,
            "row_version":row_version,"state":"uploaded","result":null,"error_code":null,"annotation":labels.remove(&id)});
        if let Some((_,lifecycle,execution,outcome,error,raw,occurrence,options)) = evidence.remove(&id) {
            let mut state = if occurrence.as_deref() == Some("cancelled") {
                "cancelled"
            } else {
                outcome.as_deref().or(execution.as_deref()).unwrap_or(if lifecycle.as_deref() == Some("cancelled") { "cancelled" } else { "waiting" })
            };
            let result = raw.as_ref().and_then(|raw| results::validated(catalog, raw, &version, width, height));
            let mut error = error.as_deref();
            if state == "success" && result.is_none() {
                state = "failure";
                error = Some("lineup_result_invalid");
            }
            detail["state"] = json!(state);
            detail["result"] = json!(result);
            detail["error_code"] = json!(error);
            for name in ["layout_hint", "recognition_mode"] {
                detail[name] = options.as_ref().and_then(|options| options.get(name)).cloned().unwrap_or_else(|| json!("auto"));
            }
        }
        let attention = results::attention(&detail);
        detail["attention_reason"] = json!(attention);
        detail["needs_attention"] = json!(attention != "none");
        detail["usable_result"] = results::usable(&detail);
        detail
    }).collect())
}

async fn annotations(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, Value>, sqlx::Error> {
    let rows = sqlx::query_as::<_, Annotation>(
        "SELECT a.record_id,a.version,a.state,a.attack_size,a.defense_size,a.updated_at,
                COALESCE(jsonb_agg(jsonb_build_object('side',s.side,'index',s.slot_index,'student_id',s.student_id,'regions',g.items)
                   ORDER BY s.side,s.slot_index) FILTER (WHERE s.side IS NOT NULL),'[]'::jsonb)
         FROM lineup_annotations a LEFT JOIN lineup_annotation_slots s ON s.record_id=a.record_id
         LEFT JOIN LATERAL (
           SELECT COALESCE(jsonb_agg(jsonb_build_object('kind',r.kind,'box',jsonb_build_array(r.x,r.y,r.width,r.height))
                     ORDER BY r.kind),'[]'::jsonb) AS items
           FROM lineup_annotation_regions r WHERE (r.record_id,r.side,r.slot_index)=(s.record_id,s.side,s.slot_index)
         ) g ON true
         WHERE a.record_id=ANY($1) GROUP BY a.record_id",
    ).bind(ids).fetch_all(conn).await?;
    Ok(rows.into_iter().map(|(id,version,state,attack,defense,updated,slots)| {
        let mut teams = serde_json::Map::new();
        for (side,size) in [("attack",attack),("defense",defense)] {
            if size > 0 { teams.insert(side.to_owned(),json!(size)); }
        }
        (id,json!({"record_id":id,"version":version,"state":state,"updated_at":updated,"slots":slots,"teams":teams}))
    }).collect())
}
