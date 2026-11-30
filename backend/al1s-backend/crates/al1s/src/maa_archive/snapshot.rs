use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use super::{
    Selection,
    wire::{MAX_DOCUMENT, MAX_RESOURCE},
};
use crate::quick_tests::Error;

const DOCUMENT_BUDGET: i64 = 32 * 1024 * 1024;
const MAX_DEPENDENT_SCRIPTS: usize = 1000;
const SCRIPT_MISSING: Error = Error::maa(
    404,
    "script_version_not_found",
    "Script version was not found",
);
const MODULE_MISSING: Error = Error::maa(409, "archive_module_missing", "Module is unavailable");
const RECOVERY_MISSING: Error = Error::maa(
    409,
    "archive_recovery_missing",
    "Recovery version is unavailable",
);
const DOCUMENT_TOO_LARGE: Error = Error::maa(
    422,
    "archive_too_large",
    "Script documents exceed archive size limits",
);
pub(super) const RESOURCE_MISSING: Error = Error::maa(
    409,
    "required_resource_missing",
    "An exported resource is not ready",
);

pub(super) struct Snapshot {
    pub scripts: Vec<Version>,
    pub strategy: Option<Value>,
    pub package: String,
    pub display_name: String,
    pub resources: Vec<Blob>,
    pub references: HashMap<Uuid, Vec<Reference>>,
}

pub(super) struct Version {
    pub id: Uuid,
    pub script_id: Uuid,
    pub name: String,
    pub hash: String,
    pub document: Value,
}

pub(super) struct Blob {
    pub id: Uuid,
    pub hash: String,
    pub bytes: i64,
    pub media_type: String,
    pub key: String,
}

pub(super) struct Reference {
    pub blob: Uuid,
    pub pointer: String,
}

struct Selected {
    id: Uuid,
    script_id: Uuid,
    application: Uuid,
    current: Option<Uuid>,
    name: String,
    kind: String,
    hash: String,
    bytes: i64,
    manifest: Option<Value>,
}

impl Selected {
    fn checked(self) -> Result<Version, Error> {
        let document = self.manifest.ok_or(DOCUMENT_TOO_LARGE)?;
        Ok(Version {
            id: self.id,
            script_id: self.script_id,
            name: self.name,
            hash: self.hash,
            document,
        })
    }
}

pub(super) async fn load(pool: &PgPool, selection: Selection) -> Result<Snapshot, Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let (roots, strategy) = match selection {
        Selection::Script { id, version } => (vec![(id, Some(version))], None),
        Selection::Strategy(id) => {
            let (roots, metadata) = strategy_roots(&mut tx, id).await?;
            (roots, Some(metadata))
        }
    };
    let base = selected(&mut tx, &roots, DOCUMENT_BUDGET).await?;
    let root = base
        .first()
        .filter(|entry| entry.script_id == roots[0].0)
        .ok_or(SCRIPT_MISSING)?;
    if strategy.is_none() && (root.current != Some(root.id) || root.kind == "standard") {
        return Err(Error::maa(
            409,
            "script_not_saved",
            "Only the current saved script can be exported",
        ));
    }
    let application = root.application;
    let (package, display_name) = sqlx::query_as::<_, (String, String)>(
        "SELECT package_name,display_name
        FROM maa_applications WHERE id=$1 AND deleted_at IS NULL",
    )
    .bind(application)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::maa(
        404,
        "application_not_found",
        "Application was not found",
    ))?;
    if base.len() != roots.len() || base.iter().any(|item| item.application != application) {
        return Err(MODULE_MISSING);
    }

    let mut seen = roots.iter().map(|(id, _)| *id).collect::<HashSet<_>>();
    let mut pending = BTreeSet::new();
    let mut remaining = DOCUMENT_BUDGET;
    let mut scripts = Vec::new();
    for item in base {
        remaining -= item.bytes;
        let version = item.checked()?;
        add_recovery(&version.document, &seen, &mut pending)?;
        scripts.push(version);
    }
    while !pending.is_empty() {
        if seen.len() + pending.len() > MAX_DEPENDENT_SCRIPTS {
            return Err(Error::maa(
                422,
                "archive_too_large",
                "Too many dependent scripts",
            ));
        }
        let batch = pending
            .iter()
            .take(8)
            .map(|id| (*id, None))
            .collect::<Vec<_>>();
        let loaded = selected(&mut tx, &batch, remaining).await?;
        if loaded.len() != batch.len() || loaded.iter().any(|item| item.application != application)
        {
            return Err(RECOVERY_MISSING);
        }
        for (id, _) in batch {
            pending.remove(&id);
            seen.insert(id);
        }
        for item in loaded {
            remaining -= item.bytes;
            let version = item.checked()?;
            add_recovery(&version.document, &seen, &mut pending)?;
            scripts.push(version);
        }
    }

    let ids = scripts.iter().map(|script| script.id).collect::<Vec<_>>();
    let rows=sqlx::query_as::<_,(Uuid,Uuid,String)>("SELECT script_version_id,blob_id,json_pointer
        FROM maa_script_version_blobs WHERE script_version_id=ANY($1) ORDER BY script_version_id,ordinal")
        .bind(&ids).fetch_all(&mut *tx).await?;
    let mut references: HashMap<Uuid, Vec<Reference>> = HashMap::new();
    let mut blob_ids = BTreeSet::new();
    for (version, blob, pointer) in rows {
        blob_ids.insert(blob);
        if blob_ids.len() > 4000 {
            return Err(Error::maa(
                422,
                "archive_too_large",
                "Too many exported resources",
            ));
        }
        references
            .entry(version)
            .or_default()
            .push(Reference { blob, pointer });
    }
    let blob_ids = blob_ids.into_iter().collect::<Vec<_>>();
    let rows = sqlx::query_as::<_, (Uuid, String, i64, String, String)>(
        "SELECT id,sha256,size_bytes,media_type,object_key
        FROM blob_objects WHERE id=ANY($1) AND status='ready' ORDER BY id",
    )
    .bind(&blob_ids)
    .fetch_all(&mut *tx)
    .await?;
    if rows.len() != blob_ids.len() {
        return Err(RESOURCE_MISSING);
    }
    let mut budget = MAX_RESOURCE as i64;
    let mut resources = Vec::with_capacity(rows.len());
    for (id, hash, bytes, media_type, key) in rows {
        if !(0..=budget).contains(&bytes) {
            return Err(Error::maa(
                422,
                "archive_too_large",
                "Export resources exceed 32 MiB",
            ));
        }
        budget -= bytes;
        resources.push(Blob {
            id,
            hash,
            bytes,
            media_type,
            key,
        });
    }
    tx.commit().await?;
    Ok(Snapshot {
        scripts,
        strategy,
        package,
        display_name,
        resources,
        references,
    })
}

async fn strategy_roots(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(Vec<(Uuid, Option<Uuid>)>, Value), Error> {
    let (name,current,version,defaults)=sqlx::query_as::<_,(String,Uuid,Option<Uuid>,Option<Value>)>(
        "SELECT s.name,s.current_version_id,v.id,v.manifest->'default_parameters'
        FROM maa_strategies s LEFT JOIN maa_strategy_versions v ON v.id=s.current_version_id AND v.strategy_id=s.id
        WHERE s.id=$1 AND s.deleted_at IS NULL AND s.current_version_id IS NOT NULL")
        .bind(id).fetch_optional(&mut **tx).await?.ok_or(Error::maa(404,"strategy_not_found","Strategy was not found"))?;
    let missing = Error::maa(409, "strategy_version_missing", "Strategy is unavailable");
    if version.is_none() {
        return Err(missing);
    }
    let modules = sqlx::query_as::<_, (Option<Uuid>, Uuid, i32)>(
        "SELECT v.script_id,m.script_version_id,m.wait_after_ms
        FROM maa_strategy_modules m LEFT JOIN maa_script_versions v ON v.id=m.script_version_id
        WHERE m.strategy_version_id=$1 ORDER BY m.position LIMIT 1003",
    )
    .bind(current)
    .fetch_all(&mut **tx)
    .await?;
    if modules.is_empty() || modules.len() > 1002 {
        return Err(missing);
    }
    let mut ordered = Vec::new();
    let mut seen = HashMap::new();
    let mut exported = Vec::new();
    for (owner, version, wait) in modules {
        let owner = owner.ok_or(Error::maa(
            409,
            "script_version_missing",
            "Module is unavailable",
        ))?;
        match seen.insert(owner, version) {
            Some(previous) if previous != version => {
                return Err(Error::maa(
                    409,
                    "archive_version_conflict",
                    "Multiple versions of one script are used",
                ));
            }
            None => ordered.push((owner, Some(version))),
            _ => {}
        }
        exported.push(json!({"source_script_id":owner,"wait_after_ms":wait}));
    }
    Ok((
        ordered,
        json!({"name":name,"modules":exported,"default_parameters":defaults.unwrap_or_else(||json!({}))}),
    ))
}

async fn selected(
    tx: &mut Transaction<'_, Postgres>,
    roots: &[(Uuid, Option<Uuid>)],
    remaining: i64,
) -> Result<Vec<Selected>, sqlx::Error> {
    let (scripts, versions): (Vec<_>, Vec<_>) = roots.iter().copied().unzip();
    let rows=sqlx::query("WITH selected AS (
        SELECT w.ordinality,s.id AS script_id,s.application_id,s.name,s.script_type,s.current_version_id,
               v.id,v.manifest_hash,octet_length(v.manifest::text)::bigint AS bytes,v.manifest
        FROM unnest($1::uuid[],$2::uuid[]) WITH ORDINALITY w(script_id,version_id,ordinality)
        JOIN maa_scripts s ON s.id=w.script_id AND s.deleted_at IS NULL
        JOIN maa_script_versions v ON v.script_id=s.id AND v.id=coalesce(w.version_id,s.current_version_id))
        SELECT id,script_id,application_id,name,script_type,current_version_id,manifest_hash,bytes,
               CASE WHEN bytes<=$3 AND sum(bytes) OVER ()<=$4 THEN manifest END AS manifest
        FROM selected ORDER BY ordinality")
        .bind(scripts).bind(versions).bind(MAX_DOCUMENT as i64).bind(remaining).fetch_all(&mut **tx).await?;
    rows.into_iter()
        .map(|row| {
            Ok(Selected {
                id: row.try_get("id")?,
                script_id: row.try_get("script_id")?,
                application: row.try_get("application_id")?,
                current: row.try_get("current_version_id")?,
                name: row.try_get("name")?,
                kind: row.try_get("script_type")?,
                hash: row.try_get("manifest_hash")?,
                bytes: row.try_get("bytes")?,
                manifest: row.try_get("manifest")?,
            })
        })
        .collect()
}

fn add_recovery(
    document: &Value,
    seen: &HashSet<Uuid>,
    pending: &mut BTreeSet<Uuid>,
) -> Result<(), Error> {
    for step in document["steps"].as_array().into_iter().flatten() {
        let Some(target) = step["failure_retry"]
            .get("process_script_id")
            .filter(|value| !value.is_null() && value.as_str() != Some(""))
        else {
            continue;
        };
        let id = target
            .as_str()
            .and_then(|value| value.parse::<Uuid>().ok())
            .ok_or(Error::maa(
                422,
                "archive_recovery_invalid",
                "Recovery identity is invalid",
            ))?;
        if !seen.contains(&id) {
            pending.insert(id);
        }
    }
    Ok(())
}
