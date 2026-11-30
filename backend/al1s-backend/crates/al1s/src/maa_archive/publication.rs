use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek},
};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{
    admission::{self, Ticket},
    imports::{FINALIZE_LOCK, PROCESSING_LIMIT},
    input::MALFORMED,
    prepare::{PreparedArchive, PreparedScript},
    resources::{self, Pending},
};
use crate::{
    maa_catalog::{StrategyDefinition, create_import_strategy},
    quick_tests::{Error, VALIDATOR_VERSION},
};

const STATE_CHANGED: Error = Error::maa(
    409,
    "archive_import_state_conflict",
    "Archive import is no longer processing",
);
const CHANGED: Error = Error::maa(
    409,
    "archive_import_version_conflict",
    "Archive import state changed concurrently",
);
const RECOVERY_MISSING: Error = Error::maa(
    422,
    "archive_recovery_missing",
    "Recovery must be a process script in this archive and application",
);
pub(super) const IMPORT_FAILED: Error = Error::maa(
    500,
    "archive_import_failed",
    "Archive import failed before any script was published",
);

struct ScriptWrite {
    id: Uuid,
    version: Uuid,
    application: Uuid,
    expected: i32,
    is_new: bool,
    document: Value,
    references: Vec<Value>,
    digest: String,
    item: Value,
}

pub(super) async fn check(pool: &PgPool, ticket: &Ticket) -> Result<(), Error> {
    let created = sqlx::query_scalar::<_, DateTime<Utc>>(
        "SELECT created_at FROM maa_import_batches
        WHERE id=$1 AND row_version=$2 AND status='processing'",
    )
    .bind(ticket.id)
    .bind(ticket.row_version)
    .fetch_optional(pool)
    .await?
    .ok_or(STATE_CHANGED)?;
    check_deadline(created, Utc::now())
}

fn check_deadline(created: DateTime<Utc>, now: DateTime<Utc>) -> Result<(), Error> {
    if now >= created + PROCESSING_LIMIT {
        return Err(Error::maa(
            409,
            "archive_import_timeout",
            "Import exceeded its processing deadline",
        ));
    }
    Ok(())
}

// Keep the validated documents but release expanded resource data before publication.
pub(super) fn documents<R: Read + Seek>(
    prepared: &mut PreparedArchive<R>,
) -> Result<Vec<PreparedScript>, Error> {
    let mut documents = Vec::new();
    for i in 0..prepared.archive.scripts.len() {
        let mut script = prepared.script(i)?;
        for reference in &prepared.archive.scripts[i].resources {
            let slot = pointer_mut(&mut script.document, &reference.pointer).ok_or(MALFORMED)?;
            *slot = Value::Null;
        }
        documents.push(script);
    }
    Ok(documents)
}

pub(super) async fn finish<R: Read + Seek>(
    pool: &PgPool,
    prepared: &PreparedArchive<R>,
    docs: Vec<PreparedScript>,
    pending: &Pending,
    ticket: &Ticket,
    correlation: Uuid,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(FINALIZE_LOCK)
        .execute(&mut *tx)
        .await?;
    let now = Utc::now();
    let (created, previous) = sqlx::query_as::<_, (DateTime<Utc>, Option<Uuid>)>(
        "SELECT created_at,strategy_id FROM maa_import_batches
        WHERE id=$1 AND row_version=$2 AND status='processing' FOR UPDATE",
    )
    .bind(ticket.id)
    .bind(ticket.row_version)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(STATE_CHANGED)?;
    check_deadline(created, now)?;
    let blobs = resources::publish(&mut tx, &prepared.archive.resources, pending, now).await?;
    let slots = admission::resolve(&mut tx, prepared).await?;
    let retained=sqlx::query_as::<_,(i32,Uuid,Uuid,String,Option<Value>)>("SELECT i.archive_ordinal,s.id,s.application_id,s.script_type,v.manifest
        FROM (SELECT archive_ordinal,script_id FROM maa_import_items WHERE batch_id=$1 ORDER BY archive_ordinal LIMIT $2) i
        JOIN maa_scripts s ON s.id=i.script_id AND s.deleted_at IS NULL
        LEFT JOIN maa_script_versions v ON v.id=s.current_version_id AND v.script_id=s.id ORDER BY s.id FOR SHARE OF s")
        .bind(ticket.id).bind(slots.len() as i64).fetch_all(&mut *tx).await?;
    let retained_ids = retained
        .iter()
        .map(|(i, id, _, _, _)| (*i, *id))
        .collect::<HashMap<_, _>>();
    let mut graph = HashMap::new();
    let mut identities = HashMap::new();
    for (_, id, app, kind, doc) in retained {
        identities.insert(id, (app, kind));
        if let Some(doc) = doc {
            graph.insert(id, targets(&doc));
        }
    }
    let ids = slots
        .iter()
        .enumerate()
        .map(|(index, slot)| {
            let ordinal = (index + 1) as i32;
            retained_ids
                .get(&ordinal)
                .copied()
                .or_else(|| slot.existing.as_ref().map(|s| s.id))
                .unwrap_or_else(Uuid::new_v4)
        })
        .collect::<Vec<_>>();
    let remap = prepared
        .archive
        .scripts
        .iter()
        .zip(&ids)
        .filter_map(|(script, id)| script.source_script_id.map(|source| (source, *id)))
        .collect::<HashMap<_, _>>();

    let mut writes = Vec::new();
    let mut new_scripts = Vec::new();
    for (index, ((archived, selected), mut document)) in prepared
        .archive
        .scripts
        .iter()
        .zip(&slots)
        .zip(docs)
        .enumerate()
    {
        if retained_ids.contains_key(&(archived.ordinal as i32)) {
            continue;
        }
        let id = ids[index];
        let version = Uuid::new_v4();
        let is_new = selected.existing.is_none();
        let expected = selected
            .existing
            .as_ref()
            .map_or(1, |script| script.row_version);
        if archived.source_script_id.is_some() {
            for step in document
                .document
                .get_mut("steps")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                let Some(target) = step
                    .get_mut("failure_retry")
                    .and_then(|retry| retry.get_mut("process_script_id"))
                else {
                    continue;
                };
                if target.is_null() || *target == "" {
                    continue;
                }
                let id = target
                    .as_str()
                    .and_then(|value| value.parse::<Uuid>().ok())
                    .and_then(|source| remap.get(&source))
                    .ok_or(RECOVERY_MISSING)?;
                *target = json!(id);
            }
        }
        let mut references = Vec::new();
        for (ordinal, reference) in archived.resources.iter().enumerate() {
            let blob = blobs.get(&reference.sha256).ok_or(MALFORMED)?;
            let slot = pointer_mut(&mut document.document, &reference.pointer).ok_or(MALFORMED)?;
            *slot = json!({"$blob":blob,"sha256":reference.sha256,"media_type":reference.media_type,"size_bytes":reference.size_bytes});
            references.push(
                json!({"script_version_id":version,"blob_id":blob,"json_pointer":reference.pointer,
                "resource_role":reference.role,"ordinal":ordinal}),
            );
        }
        if is_new {
            new_scripts.push(
                json!({"id":id,"application_id":selected.application,"name":archived.name,
            "normalized_name":selected.normalized_name,"script_type":archived.kind}),
            );
        }
        let item = json!({"archive_ordinal":archived.ordinal,"script_name":archived.name,"application_package":archived.application_package,
            "script_id":id,"script_version_id":version,"status":"imported",
            "migration_code":document.target_rebound.then_some("legacy_target_rebound")});
        graph.insert(id, targets(&document.document));
        identities.insert(id, (selected.application, archived.kind.clone()));
        let digest = al1s_maa::manifest_hash(&document.document);
        writes.push(ScriptWrite {
            id,
            version,
            application: selected.application,
            expected,
            is_new,
            digest,
            document: document.document,
            references,
            item,
        });
    }
    validate_closure(&identities, &graph)?;
    if !new_scripts.is_empty() {
        sqlx::query("INSERT INTO maa_scripts(id,application_id,name,normalized_name,script_type,status,row_version,created_at,updated_at)
            SELECT r.id,r.application_id,r.name,r.normalized_name,r.script_type,'validation_pending',1,$2,$2
            FROM jsonb_to_recordset($1) AS r(id uuid,application_id uuid,name text,normalized_name text,script_type text)")
            .bind(json!(new_scripts)).bind(now).execute(&mut *tx).await?;
    }
    persist(&mut tx, &writes, ticket.id, correlation, now).await?;
    let strategy = activate_strategy(
        &mut tx,
        prepared,
        &remap,
        &identities,
        previous,
        correlation,
        now,
    )
    .await?;
    check_deadline(created, Utc::now())?;
    let applied=sqlx::query("UPDATE maa_import_batches SET status='completed',strategy_id=$3,completed_at=$4,row_version=row_version+1
        WHERE id=$1 AND row_version=$2 AND status='processing'")
        .bind(ticket.id).bind(ticket.row_version).bind(strategy).bind(now).execute(&mut *tx).await?;
    if applied.rows_affected() != 1 {
        return Err(CHANGED);
    }
    record_completed(
        &mut tx,
        ticket.id,
        correlation,
        now,
        &prepared.logical_sha256,
        writes.len(),
        slots
            .iter()
            .map(|slot| slot.application)
            .collect::<HashSet<_>>()
            .len(),
        blobs.len(),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn persist(
    tx: &mut Transaction<'_, Postgres>,
    writes: &[ScriptWrite],
    batch: Uuid,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let candidates = writes
        .iter()
        .filter(|write| !write.is_new)
        .map(|write| write.id)
        .collect::<Vec<_>>();
    let revisions = if candidates.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_,(Uuid,i32)>("SELECT script_id,max(revision)+1 FROM maa_script_versions WHERE script_id=ANY($1) GROUP BY script_id")
            .bind(&candidates).fetch_all(&mut **tx).await?.into_iter().collect()
    };
    for chunk in writes.chunks(8) {
        let versions=chunk.iter().map(|write|json!({"id":write.version,"script_id":write.id,
            "revision":revisions.get(&write.id).copied().unwrap_or(1),"manifest_hash":write.digest,"manifest":write.document})).collect::<Vec<_>>();
        sqlx::query("INSERT INTO maa_script_versions(id,script_id,revision,schema_version,manifest_hash,manifest,created_at)
            SELECT id,script_id,revision,2,manifest_hash,manifest,$2
            FROM jsonb_to_recordset($1) AS r(id uuid,script_id uuid,revision int,manifest_hash text,manifest jsonb)")
            .bind(json!(versions)).bind(now).execute(&mut **tx).await?;
    }
    let references = writes
        .iter()
        .flat_map(|write| write.references.iter())
        .collect::<Vec<_>>();
    for chunk in references.chunks(1024) {
        sqlx::query("INSERT INTO maa_script_version_blobs(script_version_id,blob_id,json_pointer,resource_role,ordinal)
            SELECT script_version_id,blob_id,json_pointer,resource_role,ordinal
            FROM jsonb_to_recordset($1) AS r(script_version_id uuid,blob_id uuid,json_pointer text,resource_role text,ordinal int)")
            .bind(json!(chunk)).execute(&mut **tx).await?;
    }
    let script_ids = writes.iter().map(|write| write.id).collect::<Vec<_>>();
    let version_ids = writes.iter().map(|write| write.version).collect::<Vec<_>>();
    let expected = writes
        .iter()
        .map(|write| write.expected)
        .collect::<Vec<_>>();
    let is_new = writes.iter().map(|write| write.is_new).collect::<Vec<_>>();
    let applications = writes
        .iter()
        .map(|write| write.application)
        .collect::<Vec<_>>();
    if !version_ids.is_empty() {
        sqlx::query("INSERT INTO maa_script_qualification_receipts(id,script_version_id,manifest_hash,kind,status,idempotency_key,
                executor_version,diagnostic,correlation_id,created_at)
            SELECT gen_random_uuid(),v.id,v.manifest_hash,'static_check','passed',$2,$3,
                '{\"issue_count\":0,\"source\":\"archive_import\"}'::jsonb,$4,$5 FROM maa_script_versions v WHERE v.id=ANY($1)")
            .bind(&version_ids).bind(format!("archive-import:{batch}")).bind(VALIDATOR_VERSION).bind(correlation).bind(now)
            .execute(&mut **tx).await?;
        let activated=sqlx::query_scalar::<_,bool>("UPDATE maa_scripts s SET current_version_id=r.version_id,
            candidate_version_id=NULL,status='active',updated_at=$6,row_version=s.row_version+1
            FROM unnest($1::uuid[],$2::uuid[],$3::int[],$4::bool[],$5::uuid[]) AS r(id,version_id,expected,is_new,application_id)
            WHERE s.id=r.id AND s.application_id=r.application_id AND s.row_version=r.expected AND s.deleted_at IS NULL
              AND (NOT r.is_new OR (s.current_version_id IS NULL AND s.candidate_version_id IS NULL)) RETURNING r.is_new")
            .bind(script_ids).bind(version_ids).bind(expected).bind(is_new).bind(applications).bind(now).fetch_all(&mut **tx).await?;
        if activated.iter().filter(|is_new| **is_new).count()
            != writes.iter().filter(|write| write.is_new).count()
        {
            return Err(Error::maa(
                409,
                "script_version_conflict",
                "Script versions changed concurrently",
            ));
        }
        if activated.len() != writes.len() {
            return Err(Error::maa(
                409,
                "archive_overwrite_stale",
                "A confirmed script changed; confirm again",
            ));
        }
    }
    write_items(
        tx,
        batch,
        writes.iter().map(|write| &write.item).collect(),
        now,
    )
    .await
}

async fn write_items(
    tx: &mut Transaction<'_, Postgres>,
    batch: Uuid,
    items: Vec<&Value>,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    if items.is_empty() {
        return Ok(());
    }
    sqlx::query("INSERT INTO maa_import_items(id,batch_id,archive_ordinal,script_name,application_package,script_id,script_version_id,status,
            migration_code,error_code,diagnostic,created_at)
        SELECT gen_random_uuid(),$1,r.archive_ordinal,r.script_name,r.application_package,r.script_id,r.script_version_id,r.status,
            r.migration_code,r.error_code,r.diagnostic,$3 FROM jsonb_to_recordset($2) AS r(archive_ordinal int,script_name text,
                application_package text,script_id uuid,script_version_id uuid,status text,migration_code text,error_code text,diagnostic text)
        ON CONFLICT ON CONSTRAINT uq_maa_import_items_ordinal DO UPDATE SET script_name=EXCLUDED.script_name,
            application_package=EXCLUDED.application_package,script_id=EXCLUDED.script_id,script_version_id=EXCLUDED.script_version_id,
            status=EXCLUDED.status,migration_code=EXCLUDED.migration_code,error_code=EXCLUDED.error_code,
            diagnostic=EXCLUDED.diagnostic,created_at=EXCLUDED.created_at")
        .bind(batch).bind(json!(items)).bind(now).execute(&mut **tx).await?;
    Ok(())
}

async fn activate_strategy<R: Read + Seek>(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedArchive<R>,
    remap: &HashMap<Uuid, Uuid>,
    identities: &HashMap<Uuid, (Uuid, String)>,
    previous: Option<Uuid>,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<Uuid>, Error> {
    let Some(strategy) = &prepared.archive.strategy else {
        return Ok(None);
    };
    if let Some(id) = previous
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM maa_strategies WHERE id=$1 AND deleted_at IS NULL)",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await?
    {
        return Ok(Some(id));
    }
    let modules = strategy["modules"].as_array().ok_or(MALFORMED)?;
    let mut selection = Vec::new();
    for module in modules {
        let id = module["source_script_id"]
            .as_str()
            .and_then(|id| id.parse::<Uuid>().ok())
            .and_then(|id| remap.get(&id))
            .ok_or(MALFORMED)?;
        selection.push((*id, module["wait_after_ms"].as_i64().ok_or(MALFORMED)?));
    }
    let (start, wait) = selection.first().copied().ok_or(MALFORMED)?;
    let (end, _) = selection.last().copied().ok_or(MALFORMED)?;
    let process = selection[1..selection.len() - 1]
        .iter()
        .map(|(id, wait)| json!({"script_id":id,"wait_after_ms":wait}))
        .collect::<Vec<_>>();
    let definition=serde_json::from_value::<StrategyDefinition>(json!({"start_script_id":start,"start_wait_after_ms":wait,
        "end_script_id":end,"process_modules":process,"default_parameters":strategy["default_parameters"]})).map_err(|_|MALFORMED)?;
    let app = identities
        .get(&start)
        .map(|(app, _)| *app)
        .ok_or(MALFORMED)?;
    let name = strategy["name"].as_str().ok_or(MALFORMED)?;
    let (id, _) = create_import_strategy(tx, app, name, &definition, correlation, now).await?;
    Ok(Some(id))
}

pub(super) async fn fail(
    pool: &PgPool,
    logical: &str,
    pending: &Pending,
    ticket: &Ticket,
    correlation: Uuid,
    error: &Error,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    let now = Utc::now();
    let (code, message, context) = match error {
        Error::Domain { code, message, .. } => (*code, *message, None),
        Error::Detailed {
            code,
            message,
            context,
            ..
        } => (*code, message.as_str(), Some(context)),
        Error::Database(_) => ("archive_import_failed", "DatabaseError", None),
    };
    let updated=sqlx::query("UPDATE maa_import_batches SET status='failed',error_code=$3,diagnostic=$4,completed_at=$5,row_version=row_version+1
        WHERE id=$1 AND row_version=$2 AND status='processing'")
        .bind(ticket.id).bind(ticket.row_version).bind(code).bind(message.chars().take(512).collect::<String>()).bind(now).execute(&mut *tx).await?;
    if updated.rows_affected() == 0 {
        return Ok(());
    }
    let ids = pending.values().map(|(id, _)| *id).collect::<Vec<_>>();
    resources::quarantine(&mut tx, &ids, now).await?;
    if let Some(context) = context
        && let (Some(ordinal), Some(name)) = (
            context["archive_ordinal"].as_u64(),
            context["script_name"].as_str(),
        )
    {
        let rejected = json!({"archive_ordinal":ordinal,"script_name":name,"application_package":context["application_package"].as_str(),
            "status":"rejected","error_code":code,"diagnostic":context["pointer"].as_str().unwrap_or(message)});
        write_items(&mut tx, ticket.id, vec![&rejected], now).await?;
    }
    record(
        &mut tx,
        ticket.id,
        correlation,
        now,
        (
            "maa.archive_import.failed",
            "Maa script archive import failed",
            "maa.archive-import.failed.v1",
        ),
        json!({"error_code":code,"logical_sha256":logical}),
        json!({"batch_id":ticket.id,"error_code":code}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn record_completed(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    correlation: Uuid,
    now: DateTime<Utc>,
    logical: &str,
    scripts: usize,
    applications: usize,
    resources: usize,
) -> Result<(), sqlx::Error> {
    record(tx,id,correlation,now,("maa.archive_import.completed","Maa script archive import completed","maa.archive-import.completed.v1"),
        json!({"logical_sha256":logical,"scripts":scripts,"applications":applications,"unique_resources":resources}),
        json!({"batch_id":id,"logical_sha256":logical,"script_count":scripts})).await
}

async fn record(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    correlation: Uuid,
    now: DateTime<Utc>,
    kind: (&str, &str, &str),
    details: Value,
    payload: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query("WITH logged AS (INSERT INTO audit_logs(id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
        VALUES (gen_random_uuid(),'system',$4,'maa_import_batch',$1,$2,$5,$6,'maa'))
        INSERT INTO outbox_events(id,event_type,schema_version,aggregate_type,aggregate_id,correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
        VALUES (gen_random_uuid(),$7,1,'maa_import_batch',$1,$2,$3,$8,'pending',0,$3,1,'maa')")
        .bind(id).bind(correlation).bind(now).bind(kind.0).bind(details).bind(kind.1).bind(kind.2).bind(payload)
        .execute(&mut **tx).await?;
    Ok(())
}

fn targets(document: &Value) -> Vec<Uuid> {
    document["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|step| {
            let retry = &step["failure_retry"];
            if retry["enabled"] != true {
                return None;
            }
            retry["process_script_id"]
                .as_str()
                .and_then(|id| id.parse().ok())
        })
        .collect()
}

fn validate_closure(
    identities: &HashMap<Uuid, (Uuid, String)>,
    graph: &HashMap<Uuid, Vec<Uuid>>,
) -> Result<(), Error> {
    for (source, targets) in graph {
        let app = identities.get(source).ok_or(RECOVERY_MISSING)?.0;
        for target in targets {
            if identities
                .get(target)
                .is_none_or(|(owner, kind)| *owner != app || kind != "module_process")
                || !graph.contains_key(target)
            {
                return Err(RECOVERY_MISSING);
            }
        }
    }
    let mut depths = HashMap::new();
    for source in graph.keys() {
        depth(*source, graph, &mut depths, &mut HashSet::new())?;
    }
    Ok(())
}

fn depth(
    source: Uuid,
    graph: &HashMap<Uuid, Vec<Uuid>>,
    depths: &mut HashMap<Uuid, usize>,
    stack: &mut HashSet<Uuid>,
) -> Result<usize, Error> {
    const TOO_DEEP: Error = Error::maa(
        422,
        "failure_retry_depth_exceeded",
        "Imported recovery chain is too deep",
    );
    if !stack.insert(source) {
        return Err(Error::maa(
            422,
            "failure_retry_cycle",
            "Imported recovery scripts contain a cycle",
        ));
    }
    if stack.len() > 21 {
        return Err(TOO_DEEP);
    }
    let height = if let Some(height) = depths.get(&source) {
        *height
    } else {
        let mut max = 0;
        for child in &graph[&source] {
            max = max.max(depth(*child, graph, depths, stack)? + 1);
        }
        depths.insert(source, max);
        max
    };
    if height > 20 {
        return Err(TOO_DEEP);
    }
    stack.remove(&source);
    Ok(height)
}

fn pointer_mut<'a>(mut document: &'a mut Value, pointer: &str) -> Option<&'a mut Value> {
    for component in pointer.strip_prefix('/')?.split('/') {
        let key = component.replace("~1", "/").replace("~0", "~");
        document = if document.is_array() {
            if !key.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            document.get_mut(key.parse::<usize>().ok()?)?
        } else {
            document.get_mut(&key)?
        };
    }
    Some(document)
}
