use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{maa_catalog::timestamp, quick_tests::Error};

const MISSING: Error = Error::maa(404, "import_batch_not_found", "Import batch was not found");
pub(super) const PROCESSING_LIMIT: TimeDelta = TimeDelta::minutes(30);
const OPERATION_ROW: &str =
    "SELECT status,error_code,created_at,row_version FROM maa_import_batches WHERE id=$1";
pub(crate) const FINALIZE_LOCK: &str = "al1s.maa.archive-import.finalize";
const CANCELLED: &str = "archive_import_cancelled";
pub(super) const INTERRUPTED: Error = Error::maa(
    503,
    "archive_import_interrupted",
    "The platform stopped before archive publication. Retry the import after restart",
);
type OperationRow = (String, Option<String>, DateTime<Utc>, i32);

pub(crate) async fn batch(pool: &PgPool, id: Uuid) -> Result<Value, Error> {
    let row=sqlx::query("SELECT id,logical_sha256,archive_sha256,archive_schema,status,script_count,application_count,
        resource_reference_count,unique_resource_count,error_code,diagnostic,created_at,completed_at,row_version
        FROM maa_import_batches WHERE id=$1").bind(id).fetch_optional(pool).await?.ok_or(MISSING)?;
    let created = row.try_get::<DateTime<Utc>, _>("created_at")?;
    let completed = row.try_get::<Option<DateTime<Utc>>, _>("completed_at")?;
    Ok(
        json!({"batch_id":id,"logical_sha256":row.try_get::<String,_>("logical_sha256")?,
        "archive_sha256":row.try_get::<String,_>("archive_sha256")?,"archive_schema":row.try_get::<String,_>("archive_schema")?,
        "status":row.try_get::<String,_>("status")?,"script_count":row.try_get::<i32,_>("script_count")?,
        "application_count":row.try_get::<i32,_>("application_count")?,"resource_reference_count":row.try_get::<i64,_>("resource_reference_count")?,
        "unique_resource_count":row.try_get::<i32,_>("unique_resource_count")?,"error_code":row.try_get::<Option<String>,_>("error_code")?,
        "diagnostic":row.try_get::<Option<String>,_>("diagnostic")?,"created_at":timestamp(created,true),
        "completed_at":completed.map(|time|timestamp(time,true)),"row_version":row.try_get::<i32,_>("row_version")?}),
    )
}

pub(crate) async fn items(
    pool: &PgPool,
    id: Uuid,
    after: Option<i64>,
    limit: u8,
) -> Result<Value, Error> {
    let present = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM maa_import_batches WHERE id=$1)",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    if !present {
        return Err(MISSING);
    }
    let rows=sqlx::query("SELECT id,archive_ordinal,script_name,application_package,script_id,script_version_id,status,
        migration_code,error_code,diagnostic,created_at FROM maa_import_items
        WHERE batch_id=$1 AND ($2::bigint IS NULL OR archive_ordinal>$2) ORDER BY archive_ordinal LIMIT $3")
        .bind(id).bind(after).bind(i64::from(limit)).fetch_all(pool).await?;
    let next = rows
        .last()
        .filter(|_| rows.len() == usize::from(limit))
        .map(|row| row.try_get::<i32, _>("archive_ordinal"))
        .transpose()?;
    let items=rows.into_iter().map(|row| Ok(json!({"item_id":row.try_get::<Uuid,_>("id")?,
        "archive_ordinal":row.try_get::<i32,_>("archive_ordinal")?,"script_name":row.try_get::<String,_>("script_name")?,
        "application_package":row.try_get::<Option<String>,_>("application_package")?,"script_id":row.try_get::<Option<Uuid>,_>("script_id")?,
        "script_version_id":row.try_get::<Option<Uuid>,_>("script_version_id")?,"status":row.try_get::<String,_>("status")?,
        "migration_code":row.try_get::<Option<String>,_>("migration_code")?,"error_code":row.try_get::<Option<String>,_>("error_code")?,
        "diagnostic":row.try_get::<Option<String>,_>("diagnostic")?,"created_at":timestamp(row.try_get::<DateTime<Utc>,_>("created_at")?,true)})))
        .collect::<Result<Vec<_>,sqlx::Error>>()?;
    Ok(json!({"items":items,"next_after_ordinal":next}))
}

pub(crate) async fn operation(pool: &PgPool, id: Uuid) -> Result<Value, Error> {
    let row = sqlx::query_as::<_, OperationRow>(OPERATION_ROW)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(MISSING)?;
    Ok(operation_view(id, row))
}

pub(crate) async fn cancel(pool: &PgPool, id: Uuid, expected: i64) -> Result<Value, Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(FINALIZE_LOCK)
        .execute(&mut *tx)
        .await?;
    let mut row = sqlx::query_as::<_, OperationRow>(OPERATION_ROW)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::maa(
            404,
            "import_batch_not_found",
            "Import batch not found",
        ))?;
    if row.1.as_deref() != Some(CANCELLED) {
        if row.0 != "processing" || i64::from(row.3) != expected {
            return Err(Error::maa(
                409,
                "import_not_cancellable",
                "Import already ended or changed",
            ));
        }
        row=sqlx::query_as::<_,OperationRow>("UPDATE maa_import_batches
            SET status='failed',error_code=$3,diagnostic='Cancelled by user',completed_at=$4,row_version=row_version+1
            WHERE id=$1 AND row_version=$2 AND status='processing' RETURNING status,error_code,created_at,row_version")
            .bind(id).bind(expected).bind(CANCELLED).bind(Utc::now()).fetch_optional(&mut *tx).await?
            .ok_or(Error::maa(409,"import_not_cancellable","Import already changed"))?;
        sqlx::query("INSERT INTO audit_logs(id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
            VALUES (gen_random_uuid(),'user','maa.archive_import.cancelled','maa_import_batch',$1,$1,$2,'Maa archive import cancelled','maa')")
            .bind(id).bind(json!({"batch_id":id})).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(operation_view(id, row))
}

fn operation_view(id: Uuid, (status, error, created, version): OperationRow) -> Value {
    let deadline = created + PROCESSING_LIMIT;
    let processing = status == "processing";
    let state = if error.as_deref() == Some(CANCELLED) {
        "cancelled"
    } else if processing && Utc::now() >= deadline {
        "result_unknown"
    } else if processing {
        "executing"
    } else {
        &status
    };
    json!({"operation_id":id,"state":state,"error_code":error,"deadline":timestamp(deadline,false),
        "row_version":version,"can_cancel":processing})
}
