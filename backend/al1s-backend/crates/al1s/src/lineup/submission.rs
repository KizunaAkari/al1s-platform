use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{Catalog, MODEL_VERSION, records, terminals};
use crate::scheduler::control::{Error, add_occurrences, create_lineup_single};

const TASK_MISSING: Error = Error::Missing("lineup_task_not_found", "Lineup Task not found");
const RECORD_MISSING: Error = Error::Missing("lineup_not_found", "Lineup not found");
const CATALOG_CHANGED: Error =
    Error::Conflict("lineup_catalog_changed", "资料版本变化, 请重新上传或核对");
const SENT: Error = Error::Conflict("lineup_already_submitted", "所选图片已下发, 请打开原任务");
const INVALID_OPTIONS: Error =
    Error::Invalid("lineup_parameters_invalid", "阵容方向或识别方式无效");
pub(crate) const MAX_BATCH_SIZE: usize = 200;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Layout {
    #[default]
    Auto,
    Attack,
    Defense,
    LeftAttack,
    RightAttack,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Recognition {
    #[default]
    Auto,
    Portrait,
    Text,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub(crate) struct Options {
    #[serde(default)]
    layout_hint: Layout,
    #[serde(default)]
    recognition_mode: Recognition,
}

impl Options {
    fn from_saved(params: Value) -> Result<Self, Error> {
        if params.as_object().is_none_or(|fields| {
            fields
                .keys()
                .any(|key| key != "layout_hint" && key != "recognition_mode")
        }) {
            return Err(INVALID_OPTIONS);
        }
        serde_json::from_value(params).map_err(|_| INVALID_OPTIONS)
    }

    fn parameters(self) -> Map<String, Value> {
        serde_json::to_value(self)
            .expect("Lineup options serialize")
            .as_object()
            .expect("Lineup options are an object")
            .clone()
    }
}

#[derive(Deserialize)]
pub(crate) struct Run {
    terminal_id: Uuid,
    #[serde(flatten)]
    options: Options,
}

#[derive(Deserialize)]
pub(crate) struct Submit {
    pub record_ids: Vec<Uuid>,
    idempotency_key: Uuid,
    #[serde(flatten)]
    run: Run,
}

#[derive(Deserialize)]
pub(crate) struct Retry {
    idempotency_key: Uuid,
}

struct Batch {
    key: String,
    ids: Vec<Uuid>,
    terminal: Option<Uuid>,
    options: Options,
    retry_source: Option<Uuid>,
}

pub(crate) async fn submit(
    pool: &PgPool,
    catalog: &Catalog,
    input: Submit,
    correlation: Uuid,
) -> Result<Uuid, Error> {
    if input
        .record_ids
        .iter()
        .copied()
        .collect::<HashSet<_>>()
        .len()
        != input.record_ids.len()
    {
        return Err(Error::Invalid(
            "lineup_batch_size",
            "需要 1 至 200 张不重复的图片",
        ));
    }
    create_batch(
        pool,
        catalog,
        Batch {
            key: format!("lineup-batch:{}", input.idempotency_key),
            ids: input.record_ids,
            terminal: Some(input.run.terminal_id),
            options: input.run.options,
            retry_source: None,
        },
        correlation,
    )
    .await
}

pub(crate) async fn retry(
    pool: &PgPool,
    catalog: &Catalog,
    parent: Uuid,
    input: Retry,
    correlation: Uuid,
) -> Result<Uuid, Error> {
    let (terminal, params) = sqlx::query_as::<_,(Option<Uuid>,Value)>("SELECT t.requested_terminal_id,t.parameters
         FROM task_requests t WHERE t.id=$1 AND t.deleted_at IS NULL AND t.source_module IN ('lineup','lineup_batch')
         AND EXISTS(SELECT 1 FROM lineup_recognitions r WHERE r.task_id=t.id)")
        .bind(parent).fetch_optional(pool).await?.ok_or(TASK_MISSING)?;
    create_batch(
        pool,
        catalog,
        Batch {
            key: format!("lineup-retry:{}", input.idempotency_key),
            ids: Vec::new(),
            terminal,
            options: Options::from_saved(params)?,
            retry_source: Some(parent),
        },
        correlation,
    )
    .await
}

fn text_id(id: Option<Uuid>) -> String {
    id.map_or_else(|| "None".to_owned(), |value| value.to_string())
}

fn batch_digest(batch: &Batch) -> String {
    let payload = json!({"ids":batch.ids,"options":batch.options,
        "retry":text_id(batch.retry_source),"terminal":text_id(batch.terminal)});
    let compact = al1s_maa::canonical_json(&payload);
    // This receipt predates the compact scheduler hash. Its UUIDs and option tokens contain no separators.
    let legacy = compact.replace(',', ", ").replace(':', ": ");
    format!("{:x}", Sha256::digest(legacy.as_bytes()))
}

async fn create_batch(
    pool: &PgPool,
    catalog: &Catalog,
    batch: Batch,
    correlation: Uuid,
) -> Result<Uuid, Error> {
    let digest = batch_digest(&batch);
    let lock = Sha256::digest(batch.key.as_bytes());
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(i64::from_be_bytes(
            lock[..8].try_into().expect("SHA-256 prefix"),
        ))
        .execute(&mut *tx)
        .await?;
    let previous = sqlx::query_as::<_, (String, Uuid)>(
        "SELECT request_hash,task_id FROM lineup_submission_receipts WHERE key=$1",
    )
    .bind(&batch.key)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((previous_hash, task)) = previous {
        if previous_hash != digest {
            return Err(Error::Conflict(
                "idempotency_key_reused",
                "提交标识已用于其他参数",
            ));
        }
        tx.commit().await?;
        return Ok(task);
    }

    let ids = if let Some(parent) = batch.retry_source {
        let lifecycle = sqlx::query_scalar::<_,String>("SELECT lifecycle_status FROM task_requests
            WHERE id=$1 AND deleted_at IS NULL AND source_module IN ('lineup','lineup_batch') FOR UPDATE")
            .bind(parent).fetch_optional(&mut *tx).await?.ok_or(TASK_MISSING)?;
        if lifecycle == "active" {
            return Err(Error::Conflict(
                "lineup_task_active",
                "请等待当前任务全部结束再重试",
            ));
        }
        let active = sqlx::query_scalar::<_,Uuid>("SELECT t.id FROM task_requests t JOIN lineup_batches b ON b.task_id=t.id
            WHERE b.retry_source_task_id=$1 AND t.lifecycle_status='active' ORDER BY t.created_at DESC,t.id DESC LIMIT 1")
            .bind(parent).fetch_optional(&mut *tx).await?;
        if let Some(task) = active {
            write_receipt(&mut tx, &batch.key, &digest, task).await?;
            tx.commit().await?;
            return Ok(task);
        }
        records::refresh_for_retry(&mut tx, catalog, parent).await?
    } else {
        let locked = sqlx::query_as::<_, (Uuid, Option<Uuid>)>(
            "SELECT id,task_id FROM lineup_recognitions
            WHERE id=ANY($1) ORDER BY id FOR UPDATE",
        )
        .bind(&batch.ids)
        .fetch_all(&mut *tx)
        .await?;
        if locked.len() != batch.ids.len() {
            return Err(RECORD_MISSING);
        }
        if locked.iter().any(|(_, task)| task.is_some()) {
            return Err(SENT);
        }
        batch.ids.clone()
    };
    let terminal = eligible(&mut tx, batch.terminal, "请选择在线且支持识别的终端").await?;
    let mismatched = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM lineup_recognitions
        WHERE id=ANY($1) AND catalog_version<>$2)",
    )
    .bind(&ids)
    .bind(&catalog.version)
    .fetch_one(&mut *tx)
    .await?;
    if mismatched {
        return Err(CATALOG_CHANGED);
    }
    if !(1..=MAX_BATCH_SIZE).contains(&ids.len()) {
        return Err(Error::Invalid(
            "lineup_retry_empty",
            "没有需要重试的失败或待核对图片",
        ));
    }
    let task = persist_batch(&mut tx, &batch, &digest, &ids, terminal, correlation).await?;
    write_receipt(&mut tx, &batch.key, &digest, task).await?;
    tx.commit().await?;
    Ok(task)
}

async fn eligible(
    tx: &mut Transaction<'_, Postgres>,
    terminal: Option<Uuid>,
    message: &'static str,
) -> Result<Uuid, Error> {
    let invalid = Error::Invalid("lineup_terminal_unavailable", message);
    let terminal = terminal.ok_or(invalid)?;
    if !terminals(&mut **tx)
        .await?
        .iter()
        .any(|choice| choice.terminal_id == terminal && choice.available)
    {
        return Err(Error::Invalid("lineup_terminal_unavailable", message));
    }
    Ok(terminal)
}

async fn write_receipt(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    hash: &str,
    task: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO lineup_submission_receipts (key,request_hash,task_id) VALUES ($1,$2,$3)",
    )
    .bind(key)
    .bind(hash)
    .bind(task)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn persist_batch(
    tx: &mut Transaction<'_, Postgres>,
    batch: &Batch,
    digest: &str,
    ids: &[Uuid],
    terminal: Uuid,
    correlation: Uuid,
) -> Result<Uuid, Error> {
    let task = Uuid::new_v4();
    let now = Utc::now();
    let count = ids.len();
    let options = json!(batch.options);
    sqlx::query("INSERT INTO task_requests (id,idempotency_key,request_hash,name,task_type,lifecycle_status,source_module,
         logical_content_id,parameters,requested_terminal_id,timeout_seconds,max_retries,record_video,created_at,row_version)
         VALUES ($1,$2,$3,$4,'batch','active','lineup_batch',$1::uuid::text,$5,$6,180,0,false,$7,1)")
        .bind(task).bind(&batch.key).bind(digest).bind(format!("阵容识别 · {count} 张")).bind(&options)
        .bind(terminal).bind(now).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO lineup_batches (task_id,retry_source_task_id,item_count,model_version,options) VALUES ($1,$2,$3,$4,$5)")
        .bind(task).bind(batch.retry_source).bind(count as i32).bind(MODEL_VERSION).bind(&options).execute(&mut **tx).await?;
    let occurrences =
        add_occurrences(tx, task, None, None, 1, &vec![Some(now); count], now).await?;
    if batch.retry_source.is_some() {
        sqlx::query("INSERT INTO lineup_recognitions (id,blob_id,task_id,occurrence_id,terminal_id,name,width,height,
                       catalog_version,created_at,retry_source_record_id,row_version)
            SELECT gen_random_uuid(),r.blob_id,$3,b.occurrence,$4,r.name,r.width,r.height,r.catalog_version,$5,r.id,2
            FROM unnest($1::uuid[],$2::uuid[]) b(id,occurrence) JOIN lineup_recognitions r ON r.id=b.id")
            .bind(ids).bind(&occurrences).bind(task).bind(terminal).bind(now).execute(&mut **tx).await?;
    } else {
        sqlx::query("UPDATE lineup_recognitions r SET task_id=$3,occurrence_id=b.occurrence,terminal_id=$4,row_version=r.row_version+1
            FROM unnest($1::uuid[],$2::uuid[]) b(id,occurrence) WHERE r.id=b.id")
            .bind(ids).bind(&occurrences).bind(task).bind(terminal).execute(&mut **tx).await?;
    }
    write_batch_creation(tx, task, count, correlation, now).await?;
    Ok(task)
}

async fn write_batch_creation(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    count: usize,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let payload = json!({"task_id":task,"task_type":"batch","occurrence_count":count});
    sqlx::query("WITH created AS (INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,
         correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
         VALUES (gen_random_uuid(),'execution.task_created.v1',1,'task_request',$1,$2,$3,$4,'pending',0,$3,1,'maa'))
        INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
        VALUES (gen_random_uuid(),'operator','execution.task.create','task_request',$1,$2,$4,'lineup_batch_created','maa')")
        .bind(task).bind(correlation).bind(now).bind(payload).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn run(
    pool: &PgPool,
    catalog: &Catalog,
    record: Uuid,
    input: Run,
    correlation: Uuid,
) -> Result<Value, Error> {
    let mut tx = pool.begin().await?;
    let (existing, version) = sqlx::query_as::<_, (Option<Uuid>, String)>(
        "SELECT task_id,catalog_version
        FROM lineup_recognitions WHERE id=$1 FOR UPDATE",
    )
    .bind(record)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(RECORD_MISSING)?;
    if existing.is_none() {
        let terminal = eligible(
            &mut tx,
            Some(input.terminal_id),
            "请选择在线且支持阵容识别的终端",
        )
        .await?;
        if version != catalog.version {
            return Err(Error::Conflict(
                "lineup_catalog_changed",
                "资料版本已变化。请重新上传图片",
            ));
        }
        let task = create_lineup_single(
            &mut tx,
            record,
            terminal,
            input.options.parameters(),
            correlation,
        )
        .await?;
        sqlx::query("UPDATE lineup_recognitions SET task_id=$2,terminal_id=$3,row_version=row_version+1 WHERE id=$1")
            .bind(record).bind(task).bind(terminal).execute(&mut *tx).await?;
    }
    let detail = records::detail_in(&mut tx, catalog, record)
        .await?
        .ok_or(RECORD_MISSING)?;
    tx.commit().await?;
    Ok(detail)
}
