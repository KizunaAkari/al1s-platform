use chrono::Utc;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction, types::Json};
use uuid::Uuid;

use super::{
    EXECUTION_MISSING, Error, Store, TASK_MISSING,
    creation::trim,
    writes::{self, Change},
};
use crate::package::{CapabilityRequirements, FrozenExecution, persist_queued};
use crate::scheduler::definitions;

const RETRY_INCOMPLETE: Error = Error::Conflict(
    "snapshot_retry_state_incomplete",
    "Existing original snapshot retry is incomplete",
);
const SNAPSHOT_MISSING: Error = Error::Conflict(
    "execution_snapshot_missing",
    "Execution snapshot is missing",
);

#[derive(Deserialize)]
pub(crate) struct Retry {
    pub idempotency_key: String,
    pub name: Option<String>,
}

impl Store {
    pub(crate) async fn redeliver(
        &self,
        id: Uuid,
        version: i32,
        correlation: Uuid,
    ) -> Result<Value, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let status =
            sqlx::query_scalar::<_, String>("SELECT status FROM executions WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(EXECUTION_MISSING)?;
        let version = sqlx::query_scalar::<_, i32>(
            "UPDATE executions SET row_version=row_version+1 WHERE id=$1 AND row_version=$2
              AND status='waiting' RETURNING row_version",
        )
        .bind(id)
        .bind(version)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Conflict(
            "execution_redelivery_conflict",
            "Only the current waiting execution can be redelivered",
        ))?;
        debug_assert_eq!(status, "waiting");
        let attempt=sqlx::query_scalar::<_,Uuid>(
            "SELECT id FROM execution_attempts WHERE execution_id=$1 AND status IN ('queued','running') FOR UPDATE",
        ).bind(id).fetch_optional(&mut *tx).await?
            .ok_or(Error::Conflict("execution_attempt_missing","Active execution attempt is missing"))?;
        let (package, terminal, hash, protocol, before) =
            sqlx::query_as::<_, (Uuid, Uuid, String, i32, i32)>(
                "SELECT id,terminal_id,package_hash,protocol_version,row_version FROM task_packages
               WHERE attempt_id=$1 FOR UPDATE",
            )
            .bind(attempt)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Conflict(
                "task_package_missing",
                "Task package is missing",
            ))?;
        let delivery=sqlx::query_scalar::<_,i32>(
            "UPDATE task_packages SET next_delivery_at=$3,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND status='available' AND last_rejection_disposition='blocked_wait'
             RETURNING delivery_attempt_count",
        ).bind(package).bind(before).bind(now).fetch_optional(&mut *tx).await?
            .ok_or(Error::Conflict("task_package_not_blocked","Only a blocked waiting package can be redelivered manually"))?;
        let command = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO commands (id,terminal_id,command_kind,package_id,attempt_id,delivery_no,status,payload,
               available_at,created_at,row_version)
             VALUES ($1,$2,'task_package_available',$3,$4,$5,'pending',$6,$7,$7,1)",
        ).bind(command).bind(terminal).bind(package).bind(attempt).bind(delivery)
            .bind(json!({"protocol_version":protocol,"package_id":package,"package_hash":hash}))
            .bind(now).execute(&mut *tx).await?;
        writes::record_as(&mut tx,("task_package.redelivery_requested.v1","task_package.redelivery_requested",
            "blocked_package_redelivery_requested"),("task_package",package),correlation,now,
            json!({"execution_id":id,"attempt_id":attempt,"terminal_id":terminal,"command_id":command}),"platform_user").await?;
        tx.commit().await?;
        Ok(
            json!({"execution_id":id,"execution_row_version":version,"package_id":package,"package_hash":hash,
            "package_status":"available","command_id":command,"command_status":"pending","delivery_no":delivery}),
        )
    }

    pub(crate) async fn retry_original(
        &self,
        id: Uuid,
        input: Retry,
        correlation: Uuid,
    ) -> Result<Value, Error> {
        let key = trim(&input.idempotency_key);
        if key.is_empty() {
            return Err(Error::Invalid(
                "invalid_idempotency_key",
                "Idempotency key must contain 1 to 128 characters",
            ));
        }
        let requested = input.name.as_deref().map(trim);
        if requested.is_some_and(str::is_empty) {
            return Err(Error::Invalid("invalid_task_name", "Task name is invalid"));
        }
        let (task, module, name) =
            sqlx::query_as::<_, (Option<Uuid>, Option<String>, Option<String>)>(
                "SELECT t.id,t.source_module,t.name FROM executions e LEFT JOIN task_requests t
              ON t.id=e.task_request_id AND t.deleted_at IS NULL WHERE e.id=$1",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(EXECUTION_MISSING)?;
        let (Some(_), Some(module), Some(original_name)) = (task, module, name) else {
            return Err(TASK_MISSING);
        };
        require_source(&module)?;
        let name = requested
            .map(str::to_owned)
            .unwrap_or_else(|| default_name(&original_name));
        let hash = al1s_maa::manifest_hash(
            &json!({"operation":"retry_original_snapshot","source_execution_id":id,"name":name}),
        );
        let mut tx = self.pool.begin().await?;
        if let Some(existing) = retry_replay(&mut tx, key, &hash, id).await? {
            tx.commit().await?;
            return Ok(existing);
        }
        let (status, result) = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT status,result FROM executions WHERE id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(EXECUTION_MISSING)?;
        if status != "ended" || result.as_deref() != Some("failure") {
            return Err(Error::Conflict(
                "snapshot_retry_requires_failed_execution",
                "Original snapshot retry requires an ended failed execution",
            ));
        }
        let row=sqlx::query(
            "SELECT id,source_module,logical_content_id,revision_id,schema_version,manifest_hash,manifest,parameters,
                   capability_requirements,terminal_id,target_device_id,timeout_seconds,max_retries,record_video
             FROM execution_snapshots WHERE execution_id=$1",
        ).bind(id).fetch_optional(&mut *tx).await?.ok_or(SNAPSHOT_MISSING)?;
        let source: Uuid = row.try_get("id")?;
        let (task, occurrence, execution, snapshot) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let frozen = FrozenExecution {
            execution_id: execution,
            snapshot_id: snapshot,
            terminal_id: row.try_get("terminal_id")?,
            target_device_id: row.try_get("target_device_id")?,
            schema_version: row.try_get::<i32, _>("schema_version")? as u32,
            source_module: row.try_get("source_module")?,
            logical_content_id: row.try_get("logical_content_id")?,
            revision_id: row.try_get("revision_id")?,
            manifest_hash: row.try_get("manifest_hash")?,
            manifest: row.try_get::<Json<Map<String, Value>>, _>("manifest")?.0,
            parameters: row.try_get::<Json<Map<String, Value>>, _>("parameters")?.0,
            capability_requirements: row
                .try_get::<Json<CapabilityRequirements>, _>("capability_requirements")?
                .0,
            timeout_seconds: row.try_get::<i32, _>("timeout_seconds")? as u32,
            max_retries: row.try_get::<i32, _>("max_retries")? as u32,
            record_video: row.try_get("record_video")?,
        };
        require_source(&frozen.source_module)?;
        definitions::lock_task_content(&mut tx, &frozen.source_module, &frozen.logical_content_id)
            .await?;
        let now = Utc::now();
        let changed=sqlx::query(
            "INSERT INTO task_requests (id,idempotency_key,request_hash,name,task_type,lifecycle_status,source_module,
               logical_content_id,parameters,requested_terminal_id,requested_target_device_id,timeout_seconds,
               max_retries,record_video,created_at,row_version)
             SELECT $1,$2,$3,$4,'single','active',source_module,logical_content_id,parameters,
                  terminal_id,target_device_id,timeout_seconds,max_retries,record_video,$6,1
               FROM execution_snapshots WHERE id=$5 ON CONFLICT (idempotency_key) DO NOTHING",
        ).bind(task).bind(key).bind(&hash).bind(name).bind(source).bind(now).execute(&mut *tx).await?;
        if changed.rows_affected() == 0 {
            let value = retry_replay(&mut tx, key, &hash, id)
                .await?
                .ok_or(RETRY_INCOMPLETE)?;
            tx.commit().await?;
            return Ok(value);
        }
        sqlx::query(
            "INSERT INTO plan_occurrences (id,task_request_id,ordinal,scheduled_for,status,created_at,row_version)
             VALUES ($1,$2,1,$3,'materialized',$3,1)",
        ).bind(occurrence).bind(task).bind(now).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO executions (id,task_request_id,occurrence_id,terminal_id,target_device_id,status,
                    cancel_delivery_delayed,created_at,queued_at,row_version)
             VALUES ($1,$2,$3,$4,$5,'waiting',false,$6,$6,1)",
        ).bind(execution).bind(task).bind(occurrence).bind(frozen.terminal_id).bind(frozen.target_device_id)
            .bind(now).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO execution_snapshots (id,execution_id,source_module,logical_content_id,revision_id,
               schema_version,manifest_hash,manifest,parameters,capability_requirements,terminal_id,
               target_device_id,timeout_seconds,max_retries,record_video,created_at)
             SELECT $1,$2,source_module,logical_content_id,revision_id,schema_version,manifest_hash,
                 manifest,parameters,capability_requirements,terminal_id,target_device_id,timeout_seconds,
                 max_retries,record_video,$4 FROM execution_snapshots WHERE id=$3",
        ).bind(snapshot).bind(execution).bind(source).bind(now).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO execution_snapshot_blobs (snapshot_id,resource_key,blob_id,role)
             SELECT $1,resource_key,blob_id,role FROM execution_snapshot_blobs WHERE snapshot_id=$2",
        ).bind(snapshot).bind(source).execute(&mut *tx).await?;
        let delivery = persist_queued(&mut tx, &frozen, 1, now).await?;
        sqlx::query(
            "INSERT INTO task_retry_origins (task_request_id,source_execution_id,source_snapshot_id,created_at)
             VALUES ($1,$2,$3,$4)",
        ).bind(task).bind(id).bind(source).bind(now).execute(&mut *tx).await?;
        let reason = "original_snapshot_retry_created";
        let changes = [
            ("task_request", task, "active"),
            ("plan_occurrence", occurrence, "materialized"),
            ("execution", execution, "waiting"),
            ("execution_attempt", delivery.attempt, "queued"),
        ]
        .map(|(kind, id, to)| Change {
            aggregate_type: kind,
            aggregate_id: id,
            from_status: None,
            to_status: to,
            reason_code: reason,
        });
        writes::transitions(&mut tx, &changes, correlation, now).await?;
        writes::record(&mut tx,("execution.original_snapshot_retry_created.v1","execution.original_snapshot_retry.create",reason),
            ("task_request",task),correlation,now,
            json!({"task_id":task,"execution_id":execution,"source_execution_id":id,"source_snapshot_id":source})).await?;
        sqlx::query(
            "INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,correlation_id,
               occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
             VALUES (gen_random_uuid(),'task_package.available.v1',1,'task_package',$1,$2,$3,$4,'pending',0,$3,1,'maa')",
        ).bind(delivery.package).bind(correlation).bind(now).bind(json!({"terminal_id":frozen.terminal_id,
            "command_id":delivery.command,"package_id":delivery.package,"attempt_id":delivery.attempt}))
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(
            json!({"task_id":task,"occurrence_id":occurrence,"execution_id":execution,"attempt_id":delivery.attempt,
            "snapshot_id":snapshot,"source_execution_id":id,"source_snapshot_id":source}),
        )
    }
}

fn default_name(name: &str) -> String {
    let suffix = " (原快照重试)";
    let head = name
        .chars()
        .take(160 - suffix.chars().count())
        .collect::<String>();
    format!("{head}{suffix}")
}

fn require_source(module: &str) -> Result<(), Error> {
    if matches!(module, "lineup" | "lineup_batch") {
        return Err(Error::Conflict(
            "lineup_retry_requires_workspace",
            "阵容任务请通过阵容工作区重试失败子集",
        ));
    }
    Ok(())
}

async fn retry_replay(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    hash: &str,
    source: Uuid,
) -> Result<Option<Value>, Error> {
    let existing = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id,request_hash FROM task_requests WHERE idempotency_key=$1",
    )
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((id, stored)) = existing else {
        return Ok(None);
    };
    if stored != hash {
        return Err(Error::Conflict(
            "idempotency_key_reused",
            "Idempotency key was already used for a different task request",
        ));
    }
    let value=sqlx::query_scalar::<_,Value>(
        "SELECT jsonb_build_object('task_id',t.id,'occurrence_id',p.id,'execution_id',e.id,
            'attempt_id',a.id,'snapshot_id',s.id,'source_execution_id',o.source_execution_id,'source_snapshot_id',o.source_snapshot_id)
         FROM task_requests t JOIN task_retry_origins o ON o.task_request_id=t.id
         JOIN plan_occurrences p ON p.task_request_id=t.id
         JOIN executions e ON e.occurrence_id=p.id
         JOIN execution_snapshots s ON s.execution_id=e.id
         JOIN LATERAL(SELECT id FROM execution_attempts WHERE execution_id=e.id ORDER BY attempt_no,id LIMIT 1) a ON true
         WHERE t.id=$1 AND t.deleted_at IS NULL AND o.source_execution_id=$2
           AND (SELECT count(*) FROM plan_occurrences WHERE task_request_id=t.id)=1",
    ).bind(id).bind(source).fetch_optional(&mut **tx).await?.ok_or(RETRY_INCOMPLETE)?;
    Ok(Some(value))
}
