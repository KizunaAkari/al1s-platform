use al1s_maa::canonical_json;
use chrono::{DateTime, FixedOffset, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct CapabilityRequirements {
    pub schema_version: u32,
    pub min_protocol_version: u32,
    pub architectures: Vec<String>,
    pub min_memory_bytes: u64,
    pub min_storage_bytes: u64,
    pub accelerator_type: Option<String>,
    pub provider_keys: Vec<String>,
    pub requires_target_device: bool,
}

impl Default for CapabilityRequirements {
    fn default() -> Self {
        Self {
            schema_version: 1,
            min_protocol_version: 1,
            architectures: Vec::new(),
            min_memory_bytes: 0,
            min_storage_bytes: 0,
            accelerator_type: None,
            provider_keys: Vec::new(),
            requires_target_device: false,
        }
    }
}

#[derive(Serialize)]
pub struct PackageResource {
    pub blob_id: Uuid,
    pub resource_key: String,
    pub role: String,
    pub sha256: String,
    #[serde(rename = "size")]
    pub size_bytes: u64,
    pub media_type: String,
}

pub struct FrozenExecution {
    pub execution_id: Uuid,
    pub snapshot_id: Uuid,
    pub terminal_id: Uuid,
    pub target_device_id: Option<Uuid>,
    pub schema_version: u32,
    pub source_module: String,
    pub logical_content_id: String,
    pub revision_id: String,
    pub manifest_hash: String,
    pub manifest: Map<String, Value>,
    pub parameters: Map<String, Value>,
    pub capability_requirements: CapabilityRequirements,
    pub timeout_seconds: u32,
    pub max_retries: u32,
    pub record_video: bool,
}

pub struct PackageAttempt {
    pub attempt_id: Uuid,
    pub attempt_no: u32,
    pub available_at: DateTime<FixedOffset>,
    pub enqueued_at: DateTime<FixedOffset>,
}

pub struct TaskPackage {
    pub body: Value,
    pub canonical_body: String,
    pub hash: String,
}

pub(crate) struct QueuedDelivery {
    pub attempt: Uuid,
    pub package: Uuid,
    pub command: Uuid,
}

pub(crate) async fn persist_queued(
    tx: &mut Transaction<'_, Postgres>,
    frozen: &FrozenExecution,
    number: i32,
    now: DateTime<Utc>,
) -> Result<QueuedDelivery, sqlx::Error> {
    let ids = QueuedDelivery {
        attempt: Uuid::new_v4(),
        package: Uuid::new_v4(),
        command: Uuid::new_v4(),
    };
    let resources = sqlx::query_as::<_, (Uuid,String,String,String,i64,String)>(
        "SELECT r.blob_id,r.resource_key,r.role,b.sha256,b.size_bytes,b.media_type FROM execution_snapshot_blobs r
         JOIN blob_objects b ON b.id=r.blob_id WHERE r.snapshot_id=$1 AND b.status='ready' ORDER BY r.resource_key",
    ).bind(frozen.snapshot_id).fetch_all(&mut **tx).await?.into_iter()
        .map(|(blob_id,resource_key,role,sha256,size_bytes,media_type)| PackageResource {
            blob_id, resource_key, role, sha256, size_bytes: size_bytes as u64, media_type,
        }).collect::<Vec<_>>();
    let package = build(
        ids.package,
        &PackageAttempt {
            attempt_id: ids.attempt,
            attempt_no: number as u32,
            available_at: now.fixed_offset(),
            enqueued_at: now.fixed_offset(),
        },
        frozen,
        &resources,
        now.fixed_offset(),
    );
    sqlx::query("INSERT INTO execution_attempts (id,execution_id,attempt_no,status,available_at,enqueued_at,row_version)
        VALUES ($1,$2,$3,'queued',$4,$4,1)").bind(ids.attempt).bind(frozen.execution_id)
        .bind(number).bind(now).execute(&mut **tx).await?;
    sqlx::query(
        "INSERT INTO task_packages (id,attempt_id,execution_id,snapshot_id,terminal_id,target_device_id,protocol_version,
          package_schema_version,snapshot_schema_version,package_hash,manifest,status,delivery_attempt_count,
          next_delivery_at,created_at,row_version)
         VALUES ($1,$2,$3,$4,$5,$6,1,1,$7,$8,$9,'available',1,$10,$10,1)",
    ).bind(ids.package).bind(ids.attempt).bind(frozen.execution_id).bind(frozen.snapshot_id).bind(frozen.terminal_id)
        .bind(frozen.target_device_id).bind(frozen.schema_version as i32).bind(&package.hash).bind(package.body)
        .bind(now).execute(&mut **tx).await?;
    sqlx::query(
        "INSERT INTO commands (id,terminal_id,command_kind,package_id,attempt_id,delivery_no,status,payload,
            available_at,created_at,row_version)
         VALUES ($1,$2,'task_package_available',$3,$4,1,'pending',$5,$6,$6,1)",
    ).bind(ids.command).bind(frozen.terminal_id).bind(ids.package).bind(ids.attempt)
        .bind(json!({"protocol_version":1,"package_id":ids.package,"package_hash":package.hash}))
        .bind(now).execute(&mut **tx).await?;
    Ok(ids)
}

pub fn build(
    package_id: Uuid,
    attempt: &PackageAttempt,
    snapshot: &FrozenExecution,
    resources: &[PackageResource],
    created_at: DateTime<FixedOffset>,
) -> TaskPackage {
    let body = json!({
        "protocol_version": 1,
        "package_schema_version": 1,
        "snapshot_schema_version": snapshot.schema_version,
        "package_id": package_id,
        "execution_id": snapshot.execution_id,
        "attempt_id": attempt.attempt_id,
        "queue_order": {
            "available_at": time(attempt.available_at),
            "enqueued_at": time(attempt.enqueued_at),
        },
        "snapshot_id": snapshot.snapshot_id,
        "terminal_id": snapshot.terminal_id,
        "target_device_id": snapshot.target_device_id,
        "created_at": time(created_at),
        "source": {
            "module": snapshot.source_module,
            "logical_content_id": snapshot.logical_content_id,
            "revision_id": snapshot.revision_id,
            "manifest_hash": snapshot.manifest_hash,
        },
        "manifest": snapshot.manifest,
        "resources": resources,
        "parameters": snapshot.parameters,
        "capability_requirements": snapshot.capability_requirements,
        "timeout_seconds": snapshot.timeout_seconds,
        "attempt_no": attempt.attempt_no,
        "max_retries": snapshot.max_retries,
        "record_video": snapshot.record_video,
    });
    let canonical_body = canonical_json(&body);
    let hash = format!("{:x}", Sha256::digest(canonical_body.as_bytes()));
    TaskPackage {
        body,
        canonical_body,
        hash,
    }
}

pub(crate) fn time(value: DateTime<FixedOffset>) -> String {
    let precision = if value.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    value.to_rfc3339_opts(precision, false)
}
