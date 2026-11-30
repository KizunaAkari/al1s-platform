use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction, types::Json};
use tokio::sync::watch;
use uuid::Uuid;

use super::definitions::{self, Definition, invalid};
use crate::package::{CapabilityRequirements, FrozenExecution, persist_queued};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/scheduler_selection.rs"]
mod scheduler_selection;

pub(super) struct Candidate {
    pub occurrence: Uuid,
    task: Uuid,
    pub source: String,
    pub content: String,
    pub parameters: Map<String, Value>,
    terminal: Option<Uuid>,
    target: Option<Uuid>,
    timeout: i32,
    retries: i32,
    video: bool,
}

struct Resource {
    terminal: Uuid,
    protocol: i32,
    architecture: String,
    memory: i64,
    storage: i64,
    accelerator: Option<String>,
    providers: Vec<String>,
    devices: Vec<Uuid>,
}

pub(super) async fn due(
    pool: &PgPool,
    worker: Uuid,
    stop: &watch::Receiver<bool>,
) -> Result<u64, sqlx::Error> {
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    if !platform_open(&mut tx).await? {
        return Ok(0);
    }
    let candidates = claim(&mut tx, worker, now).await?;
    tx.commit().await?;
    if candidates.is_empty() || *stop.borrow() {
        return Ok(0);
    }
    let definitions = definitions::resolve(pool, &candidates).await?;
    if *stop.borrow() {
        return Ok(0);
    }

    let mut requirements: BTreeMap<Uuid, BTreeSet<&str>> = BTreeMap::new();
    for candidate in &candidates {
        if let Some(device) = candidate.target.filter(|_| candidate.terminal.is_none()) {
            let definition = definitions
                .get(&candidate.occurrence)
                .ok_or_else(|| invalid("execution definition unavailable"))?;
            requirements.entry(device).or_default().extend(
                definition
                    .capability
                    .provider_keys
                    .iter()
                    .map(String::as_str),
            );
        }
    }
    if !requirements.is_empty() {
        let mut path_tx = pool.begin().await?;
        if !platform_open(&mut path_tx).await? {
            return Ok(0);
        }
        crate::device_paths::qualify(&mut path_tx, &requirements).await?;
        path_tx.commit().await?;
    }

    let mut tx = pool.begin().await?;
    if !platform_open(&mut tx).await? {
        return Ok(0);
    }
    let resources = resources(&mut tx, &candidates).await?;
    let mut prepared = Vec::new();
    for candidate in candidates {
        let definition = definitions
            .get(&candidate.occurrence)
            .ok_or_else(|| invalid("execution definition unavailable"))?;
        if let Some((terminal, target)) = select(&candidate, &definition.capability, &resources) {
            prepared.push((candidate, definition.clone(), terminal, target));
        }
    }
    if prepared.is_empty() || *stop.borrow() {
        return Ok(0);
    }
    // Share the schedule-before-task lock order used by operator controls.
    let tasks: Vec<_> = prepared
        .iter()
        .map(|(candidate, _, _, _)| candidate.task)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let paused: BTreeSet<_> = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT task_request_id,status FROM task_schedules WHERE task_request_id=ANY($1)
         ORDER BY id FOR UPDATE",
    )
    .bind(&tasks)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .filter_map(|(task, status)| (status != "active").then_some(task))
    .collect();
    let active: BTreeSet<_> = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM task_requests WHERE id=ANY($1) AND lifecycle_status='active'
           AND deleted_at IS NULL ORDER BY id FOR UPDATE",
    )
    .bind(&tasks)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    prepared.retain(|(candidate, _, _, _)| {
        active.contains(&candidate.task) && !paused.contains(&candidate.task)
    });
    let blob_ids: BTreeSet<_> = prepared
        .iter()
        .flat_map(|(_, definition, _, _)| definition.blobs.iter().map(|blob| blob.blob_id))
        .collect();
    if !blob_ids.is_empty() {
        let ready = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM blob_objects WHERE id=ANY($1) AND status='ready' ORDER BY id FOR SHARE",
        )
        .bind(blob_ids.iter().copied().collect::<Vec<_>>())
        .fetch_all(&mut *tx)
        .await?;
        if ready.len() != blob_ids.len() {
            return Err(invalid("execution snapshot resource is not ready"));
        }
    }
    let correlation = Uuid::new_v4();
    let mut count = 0;
    for (candidate, definition, terminal, device) in prepared {
        if *stop.borrow() {
            break;
        }
        let changed = sqlx::query(
            "UPDATE plan_occurrences o SET status='materialized',settled_at=$3,materialization_owner=NULL,
                materialization_expires_at=NULL,row_version=o.row_version+1
             WHERE o.id=$1 AND o.status='planned' AND o.materialization_owner=$2 AND o.materialization_expires_at>$3
               AND EXISTS(SELECT 1 FROM task_requests t WHERE t.id=o.task_request_id AND t.lifecycle_status='active')
               AND (o.schedule_id IS NULL OR EXISTS(SELECT 1 FROM task_schedules s WHERE s.id=o.schedule_id AND s.status='active'))",
        ).bind(candidate.occurrence).bind(worker).bind(Utc::now()).execute(&mut *tx).await?;
        if changed.rows_affected() != 1 {
            continue;
        }
        admit(&mut tx, terminal, device).await?;
        definitions::authorize(&mut tx, &candidate.content, definition.application, device).await?;
        materialize(
            &mut tx,
            candidate,
            &definition,
            (terminal, device),
            correlation,
            now,
        )
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

async fn platform_open(tx: &mut Transaction<'_, Postgres>) -> Result<bool, sqlx::Error> {
    crate::component_operations::lock_admission(tx).await?;
    sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM component_operations WHERE scope='platform'
         AND state IN ('accepted','preparing','switching','verifying','unknown'))",
    )
    .fetch_one(&mut **tx)
    .await
}

async fn claim(
    tx: &mut Transaction<'_, Postgres>,
    worker: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<Candidate>, sqlx::Error> {
    let rows = sqlx::query(
        "WITH due AS (
           SELECT o.id FROM plan_occurrences o JOIN task_requests t ON t.id=o.task_request_id
             LEFT JOIN task_schedules s ON s.id=o.schedule_id
             LEFT JOIN plan_occurrences p ON p.task_request_id=o.task_request_id AND p.ordinal=o.ordinal-1
             LEFT JOIN executions prev ON prev.occurrence_id=p.id
           WHERE t.lifecycle_status='active' AND o.status='planned' AND
             (o.materialization_owner IS NULL OR o.materialization_expires_at<=$1)
             AND ((o.schedule_id IS NULL AND o.scheduled_for<=$1 AND
                   (t.task_type<>'batch' OR o.ordinal=1 OR prev.status IN ('ended','cancelled','timed_out')))
               OR (s.schedule_type='timed' AND s.status='active' AND o.scheduled_for<=$1)
               OR (s.schedule_type='loop' AND s.status='active' AND
                   (o.ordinal=1 OR prev.status IN ('ended','cancelled','timed_out'))))
           ORDER BY coalesce(o.scheduled_for,o.created_at),t.created_at,o.ordinal,o.id
           LIMIT 50 FOR UPDATE OF o SKIP LOCKED
         ), claimed AS (
           UPDATE plan_occurrences o SET materialization_owner=$2,materialization_expires_at=$1+INTERVAL '2 minutes',
              row_version=o.row_version+1 FROM due WHERE o.id=due.id
           RETURNING o.id,o.task_request_id,o.scheduled_for,o.created_at,o.ordinal
         )
         SELECT c.id AS occurrence,t.id AS task,t.source_module,t.logical_content_id,t.parameters,
                t.requested_terminal_id,t.requested_target_device_id,t.timeout_seconds,t.max_retries,t.record_video
         FROM claimed c JOIN task_requests t ON t.id=c.task_request_id
         ORDER BY coalesce(c.scheduled_for,c.created_at),c.ordinal,c.id",
    ).bind(now).bind(worker).fetch_all(&mut **tx).await?;
    rows.into_iter()
        .map(|row| {
            let Value::Object(parameters) = row.try_get::<Value, _>("parameters")? else {
                return Err(invalid("execution parameters must be an object"));
            };
            Ok(Candidate {
                occurrence: row.try_get("occurrence")?,
                task: row.try_get("task")?,
                source: row.try_get("source_module")?,
                content: row.try_get("logical_content_id")?,
                parameters,
                terminal: row.try_get("requested_terminal_id")?,
                target: row.try_get("requested_target_device_id")?,
                timeout: row.try_get("timeout_seconds")?,
                retries: row.try_get("max_retries")?,
                video: row.try_get("record_video")?,
            })
        })
        .collect()
}

async fn resources(
    tx: &mut Transaction<'_, Postgres>,
    candidates: &[Candidate],
) -> Result<Vec<Resource>, sqlx::Error> {
    let terminal_ids: Vec<_> = candidates.iter().filter_map(|item| item.terminal).collect();
    let device_ids: Vec<_> = candidates.iter().filter_map(|item| item.target).collect();
    let unrestricted = candidates
        .iter()
        .any(|item| item.terminal.is_none() && item.target.is_none());
    let rows = sqlx::query_as::<_, (Uuid,i32,String,i64,i64,Option<String>,Json<Vec<String>>)>(
        "SELECT t.id,p.protocol_version,p.architecture,p.memory_bytes,p.storage_available_bytes,p.accelerator_type,p.provider_keys
         FROM terminals t JOIN terminal_capability_profiles p ON p.id=t.current_capability_profile_id
         WHERE t.deleted_at IS NULL AND t.service_status='online' AND t.acceptance_status='accepting'
           AND ($3 OR t.id=ANY($1) OR EXISTS(
             SELECT 1 FROM target_devices d WHERE d.managing_terminal_id=t.id AND d.deleted_at IS NULL AND d.id=ANY($2)
               AND NOT EXISTS (SELECT 1 FROM device_authorities x WHERE x.device_id=d.id AND x.state<>'active')
           ))
           AND NOT EXISTS (SELECT 1 FROM component_operations op
             WHERE op.state IN ('accepted','preparing','switching','verifying','unknown')
               AND op.scope IN ('platform','terminal:'||t.id::text))
         ORDER BY t.id LIMIT 100",
    ).bind(&terminal_ids).bind(&device_ids).bind(unrestricted).fetch_all(&mut **tx).await?;
    let selected: Vec<_> = rows.iter().map(|row| row.0).collect();
    let mut devices: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    if !selected.is_empty() {
        for (id, terminal) in sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT d.id,d.managing_terminal_id FROM target_devices d WHERE d.deleted_at IS NULL
               AND d.managing_terminal_id=ANY($1)
               AND NOT EXISTS(SELECT 1 FROM device_authorities a WHERE a.device_id=d.id AND a.state<>'active')
             ORDER BY d.id",
        )
        .bind(&selected)
        .fetch_all(&mut **tx)
        .await?
        {
            devices.entry(terminal).or_default().push(id);
        }
    }
    Ok(rows
        .into_iter()
        .map(
            |(terminal, protocol, architecture, memory, storage, accelerator, providers)| {
                Resource {
                    terminal,
                    protocol,
                    architecture,
                    memory,
                    storage,
                    accelerator,
                    providers: providers.0,
                    devices: devices.remove(&terminal).unwrap_or_default(),
                }
            },
        )
        .collect())
}

fn select(
    candidate: &Candidate,
    need: &CapabilityRequirements,
    resources: &[Resource],
) -> Option<(Uuid, Option<Uuid>)> {
    for resource in resources {
        if candidate
            .terminal
            .is_some_and(|terminal| terminal != resource.terminal)
            || i64::from(resource.protocol) < i64::from(need.min_protocol_version)
            || (resource.memory.max(0) as u64) < need.min_memory_bytes
            || (resource.storage.max(0) as u64) < need.min_storage_bytes
            || (!need.architectures.is_empty()
                && !need.architectures.contains(&resource.architecture))
            || (need.accelerator_type.is_some() && need.accelerator_type != resource.accelerator)
            || !need
                .provider_keys
                .iter()
                .all(|provider| resource.providers.contains(provider))
        {
            continue;
        }
        if let Some(device) = candidate.target {
            if resource.devices.contains(&device) {
                return Some((resource.terminal, Some(device)));
            }
        } else if !need.requires_target_device {
            return Some((resource.terminal, None));
        } else if let Some(device) = resource.devices.first() {
            return Some((resource.terminal, Some(*device)));
        }
    }
    None
}

async fn admit(
    tx: &mut Transaction<'_, Postgres>,
    terminal: Uuid,
    device: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    if let Some(device) = device {
        let manager = sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT managing_terminal_id FROM target_devices WHERE id=$1 AND deleted_at IS NULL
               AND mode IN ('mounted','standalone') FOR UPDATE",
        )
        .bind(device)
        .fetch_optional(&mut **tx)
        .await?
        .flatten();
        if manager != Some(terminal) {
            return Err(invalid("target assignment changed"));
        }
        let blocked = sqlx::query_scalar::<_,bool>(
            "SELECT EXISTS(SELECT 1 FROM device_authorities WHERE device_id=$1 AND state<>'active')",
        ).bind(device).fetch_one(&mut **tx).await?;
        if blocked {
            return Err(invalid("device authority is changing"));
        }
    }
    let blocked = sqlx::query_scalar::<_,bool>(
        "SELECT EXISTS(SELECT 1 FROM component_operations
         WHERE scope IN ('platform','terminal:'||$1::text) AND state IN ('accepted','preparing','switching','verifying','unknown'))",
    ).bind(terminal.to_string()).fetch_one(&mut **tx).await?;
    if blocked {
        return Err(invalid("component upgrade blocks new work"));
    }
    Ok(())
}

async fn materialize(
    tx: &mut Transaction<'_, Postgres>,
    candidate: Candidate,
    definition: &Arc<Definition>,
    resource: (Uuid, Option<Uuid>),
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let (terminal, device) = resource;
    let execution = Uuid::new_v4();
    let snapshot = Uuid::new_v4();
    let frozen = FrozenExecution {
        execution_id: execution,
        snapshot_id: snapshot,
        terminal_id: terminal,
        target_device_id: device,
        schema_version: 1,
        source_module: candidate.source,
        logical_content_id: candidate.content,
        revision_id: definition.revision.clone(),
        manifest_hash: definition.hash.clone(),
        manifest: definition.manifest.clone(),
        parameters: candidate.parameters,
        capability_requirements: definition.capability.clone(),
        timeout_seconds: candidate.timeout as u32,
        max_retries: candidate.retries as u32,
        record_video: candidate.video,
    };
    sqlx::query(
        "INSERT INTO executions (id,task_request_id,occurrence_id,terminal_id,target_device_id,status,
            cancel_delivery_delayed,created_at,row_version)
         VALUES ($1,$2,$3,$4,$5,'waiting',false,$6,1)",
    ).bind(execution).bind(candidate.task).bind(candidate.occurrence).bind(terminal).bind(device)
        .bind(now).execute(&mut **tx).await?;
    sqlx::query(
        "INSERT INTO execution_snapshots (id,execution_id,source_module,logical_content_id,revision_id,
           schema_version,manifest_hash,manifest,parameters,capability_requirements,terminal_id,
           target_device_id,timeout_seconds,max_retries,record_video,created_at)
         VALUES ($1,$2,$3,$4,$5,1,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)",
    ).bind(snapshot).bind(execution).bind(&frozen.source_module).bind(&frozen.logical_content_id)
        .bind(&frozen.revision_id).bind(&frozen.manifest_hash).bind(Json(&frozen.manifest))
        .bind(Json(&frozen.parameters)).bind(Json(&frozen.capability_requirements)).bind(terminal).bind(device)
        .bind(candidate.timeout).bind(candidate.retries).bind(candidate.video).bind(now).execute(&mut **tx).await?;
    if !definition.blobs.is_empty() {
        let ids: Vec<_> = definition.blobs.iter().map(|blob| blob.blob_id).collect();
        let keys: Vec<_> = definition
            .blobs
            .iter()
            .map(|blob| blob.key.as_str())
            .collect();
        let roles: Vec<_> = definition
            .blobs
            .iter()
            .map(|blob| blob.role.as_str())
            .collect();
        sqlx::query(
            "INSERT INTO execution_snapshot_blobs (snapshot_id,resource_key,blob_id,role)
             SELECT $1,ref.key,ref.blob,ref.role FROM unnest($2::uuid[],$3::text[],$4::text[]) ref(blob,key,role)",
        ).bind(snapshot).bind(ids).bind(keys).bind(roles).execute(&mut **tx).await?;
    }
    let queued = persist_queued(tx, &frozen, 1, now).await?;
    sqlx::query(
        "INSERT INTO state_transitions (id,aggregate_type,aggregate_id,from_status,to_status,actor_type,reason_code,correlation_id,occurred_at)
         VALUES (gen_random_uuid(),'plan_occurrence',$1,'planned','materialized','system','execution_materialized',$4,$5),
                (gen_random_uuid(),'execution',$2,NULL,'waiting','system','execution_materialized',$4,$5),
                (gen_random_uuid(),'execution_attempt',$3,NULL,'queued','operator','initial_attempt_queued',$4,$5)",
    ).bind(candidate.occurrence).bind(execution).bind(queued.attempt).bind(correlation).bind(now).execute(&mut **tx).await?;
    record(
        tx,
        ("task_package.available.v1", "task_package", queued.package),
        (
            "execution.package.publish",
            "task_package_available",
            "operator",
        ),
        correlation,
        now,
        json!({"terminal_id":terminal,"command_id":queued.command,"package_id":queued.package,
           "attempt_id":queued.attempt}),
    )
    .await?;
    record(
        tx,
        ("execution.materialized.v1", "execution", execution),
        ("execution.materialize", "execution_materialized", "system"),
        correlation,
        now,
        json!({"execution_id":execution,"occurrence_id":candidate.occurrence,"snapshot_id":snapshot,
           "terminal_id":terminal,"target_device_id":device}),
    )
    .await
}

async fn record(
    tx: &mut Transaction<'_, Postgres>,
    event: (&str, &str, Uuid),
    audit: (&str, &str, &str),
    correlation: Uuid,
    now: DateTime<Utc>,
    payload: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH outbox AS (
          INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,correlation_id,
             occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
          VALUES (gen_random_uuid(),$1,1,$2,$3,$4,$5,$6,'pending',0,$5,1,'maa'))
         INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
         VALUES (gen_random_uuid(),$7,$8,$2,$3,$4,$6::jsonb||jsonb_build_object('reason_code',$9::text),$9,'maa')",
    ).bind(event.0).bind(event.1).bind(event.2).bind(correlation).bind(now).bind(payload)
        .bind(audit.2).bind(audit.0).bind(audit.1).execute(&mut **tx).await?;
    Ok(())
}
