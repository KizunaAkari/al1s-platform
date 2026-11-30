use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek};

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{
    imports::{FINALIZE_LOCK, PROCESSING_LIMIT},
    prepare::PreparedArchive,
};
use crate::{maa_catalog::normalize_script_name, quick_tests::Error};

const CHANGED: Error = Error::maa(
    409,
    "archive_import_version_conflict",
    "Archive import state changed concurrently",
);
const MISSING_CATEGORY: Error = Error::maa(
    422,
    "archive_category_missing",
    "Application package is required",
);

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_archive_admission.rs"]
mod tests;

pub(super) struct Ticket {
    pub id: Uuid,
    pub row_version: i32,
    pub replayed: bool,
}

pub(super) struct ExistingScript {
    pub id: Uuid,
    pub row_version: i32,
}

pub(super) struct ImportSlot {
    pub application: Uuid,
    pub normalized_name: String,
    pub existing: Option<ExistingScript>,
}

pub(super) async fn start<R: Read + Seek>(
    pool: &PgPool,
    prepared: &PreparedArchive<R>,
) -> Result<Ticket, Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(FINALIZE_LOCK)
        .execute(&mut *tx)
        .await?;
    let old = sqlx::query_as::<_, (Uuid, String, i32, DateTime<Utc>, Option<Uuid>)>(
        "SELECT id,status,row_version,created_at,strategy_id
        FROM maa_import_batches WHERE logical_sha256=$1 FOR UPDATE",
    )
    .bind(&prepared.logical_sha256)
    .fetch_optional(&mut *tx)
    .await?;
    let now = Utc::now();
    let ticket = if let Some((id, status, mut row_version, created, strategy)) = old {
        if status == "completed"
            && retained(
                &mut tx,
                id,
                prepared.archive.scripts.len(),
                prepared.archive.strategy.is_some(),
                strategy,
            )
            .await?
        {
            tx.commit().await?;
            return Ok(Ticket {
                id,
                row_version,
                replayed: true,
            });
        }
        if status == "processing" {
            if created + PROCESSING_LIMIT > now {
                return Err(Error::detailed(
                    409,
                    "archive_import_in_progress",
                    "The same logical archive is already being imported",
                    json!({"batch_id":id}),
                ));
            }
            row_version=sqlx::query_scalar::<_,i32>("UPDATE maa_import_batches SET status='failed',error_code='archive_import_interrupted',
                diagnostic='Previous import expired',completed_at=$3,row_version=row_version+1
                WHERE id=$1 AND row_version=$2 AND status='processing' RETURNING row_version")
                .bind(id).bind(row_version).bind(now).fetch_optional(&mut *tx).await?.ok_or(CHANGED)?;
        }
        resolve(&mut tx, prepared).await?;
        let row_version=sqlx::query_scalar::<_,i32>("UPDATE maa_import_batches SET status='processing',archive_sha256=$3,
            error_code=NULL,diagnostic=NULL,completed_at=NULL,created_at=$4,row_version=row_version+1
            WHERE id=$1 AND row_version=$2 AND status IN ('failed','completed') RETURNING row_version")
            .bind(id).bind(row_version).bind(&prepared.archive.archive_sha256).bind(now).fetch_optional(&mut *tx).await?.ok_or(CHANGED)?;
        Ticket {
            id,
            row_version,
            replayed: false,
        }
    } else {
        resolve(&mut tx, prepared).await?;
        let archive = &prepared.archive;
        let id=sqlx::query_scalar::<_,Uuid>("INSERT INTO maa_import_batches (id,logical_sha256,archive_sha256,archive_schema,status,
            script_count,application_count,resource_reference_count,unique_resource_count,created_at,row_version)
            VALUES (gen_random_uuid(),$1,$2,$3,'processing',$4,$5,$6,$7,$8,1) RETURNING id")
            .bind(&prepared.logical_sha256).bind(&archive.archive_sha256).bind(&archive.schema)
            .bind(archive.scripts.len() as i32).bind(archive.categories.len() as i32).bind(archive.resource_reference_count as i64)
            .bind(archive.resources.len() as i32).bind(now).fetch_one(&mut *tx).await?;
        Ticket {
            id,
            row_version: 1,
            replayed: false,
        }
    };
    tx.commit().await?;
    Ok(ticket)
}

async fn retained(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    scripts: usize,
    with_strategy: bool,
    strategy: Option<Uuid>,
) -> Result<bool, Error> {
    let (count,strategy_retained)=sqlx::query_as::<_,(i64,bool)>("SELECT
        (SELECT count(*) FROM (SELECT script_id FROM maa_import_items WHERE batch_id=$1 ORDER BY archive_ordinal LIMIT $2) i
         JOIN maa_scripts s ON s.id=i.script_id AND s.deleted_at IS NULL),
        (NOT $3 OR EXISTS(SELECT 1 FROM maa_strategies s WHERE s.id=$4 AND s.deleted_at IS NULL))")
        .bind(id).bind(scripts as i64).bind(with_strategy).bind(strategy).fetch_one(&mut **tx).await?;
    Ok(count == scripts as i64 && strategy_retained)
}

pub(super) async fn resolve<R: Read + Seek>(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &PreparedArchive<R>,
) -> Result<Vec<ImportSlot>, Error> {
    let scripts = &prepared.archive.scripts;
    if !(1..=1000).contains(&scripts.len()) {
        return Err(Error::maa(
            422,
            "archive_script_count",
            "Archive must contain 1 to 1000 scripts",
        ));
    }
    let packages = scripts
        .iter()
        .map(|script| {
            script
                .application_package
                .as_deref()
                .ok_or(MISSING_CATEGORY)
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    let packages = packages.into_iter().map(str::to_owned).collect::<Vec<_>>();
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id,package_name FROM maa_applications
        WHERE package_name=ANY($1) AND deleted_at IS NULL ORDER BY id FOR UPDATE",
    )
    .bind(&packages)
    .fetch_all(&mut **tx)
    .await?;
    let mut by_package: HashMap<String, Vec<Uuid>> = HashMap::new();
    for (id, package) in rows {
        by_package.entry(package).or_default().push(id);
    }
    let mut apps = HashMap::new();
    for package in &packages {
        let selected = prepared.selection.target_applications.get(package);
        let choices = by_package
            .get(package)
            .into_iter()
            .flatten()
            .filter(|id| selected.is_none_or(|selected| selected == *id))
            .copied()
            .collect::<Vec<_>>();
        let [app] = choices.as_slice() else {
            return Err(Error::detailed(
                409,
                "archive_application_selection_required",
                "Select one existing category matching the application package",
                json!({"application_package":package,"application_ids":choices}),
            ));
        };
        apps.insert(package.as_str(), *app);
    }
    let (ids, names): (Vec<_>, Vec<_>) = scripts
        .iter()
        .map(|script| {
            Ok((
                *apps
                    .get(
                        script
                            .application_package
                            .as_deref()
                            .ok_or(MISSING_CATEGORY)?,
                    )
                    .ok_or(MISSING_CATEGORY)?,
                normalize_script_name(&script.name)?,
            ))
        })
        .collect::<Result<Vec<_>, Error>>()?
        .into_iter()
        .unzip();
    let rows=sqlx::query_as::<_,(Uuid,Uuid,String,String,String,i32)>("WITH matches AS (
        SELECT s.id FROM unnest($1::uuid[],$2::text[]) AS k(app,name)
        JOIN maa_scripts s ON s.application_id=k.app AND s.normalized_name=k.name WHERE s.deleted_at IS NULL
        UNION
        SELECT id FROM maa_scripts WHERE application_id=ANY($1) AND deleted_at IS NULL AND script_type IN ('module_start','module_end'))
        SELECT s.id,s.application_id,s.name,s.normalized_name,s.script_type,s.row_version
        FROM matches m JOIN maa_scripts s ON s.id=m.id WHERE s.deleted_at IS NULL ORDER BY s.id FOR UPDATE OF s")
        .bind(&ids).bind(&names).fetch_all(&mut **tx).await?;
    let mut named = HashMap::new();
    let mut boundaries = HashMap::new();
    for (id, application, name, normalized, kind, row_version) in &rows {
        let candidate = (
            *id,
            *application,
            name.as_str(),
            kind.as_str(),
            *row_version,
        );
        named.insert((*application, normalized.as_str()), candidate);
        if matches!(kind.as_str(), "module_start" | "module_end") {
            boundaries.insert((*application, kind.as_str()), candidate);
        }
    }
    let mut slots = Vec::new();
    let mut seen_names = HashSet::new();
    let mut confirmed = BTreeMap::new();
    let mut warnings = Vec::new();
    for ((script, application), normalized_name) in scripts.iter().zip(ids).zip(names) {
        if script.kind == "standard" {
            return Err(Error::maa(
                422,
                "archive_script_type_unsupported",
                "Normal scripts are removed",
            ));
        }
        let named = named.get(&(application, normalized_name.as_str()));
        if named.is_some_and(|candidate| candidate.3 != script.kind) {
            return Err(Error::maa(
                409,
                "archive_script_type_conflict",
                "Name belongs to another type",
            ));
        }
        let target = if script.kind == "module_process" {
            named
        } else {
            Some(
                boundaries
                    .get(&(application, script.kind.as_str()))
                    .ok_or(Error::maa(
                        409,
                        "archive_boundary_missing",
                        "Category start/end script is missing",
                    ))?,
            )
        };
        let existing = if let Some(&(id, application, name, kind, row_version)) = target {
            if confirmed.insert(id, i64::from(row_version)).is_some() {
                return Err(duplicate_target());
            }
            warnings.push(json!({"script_id":id,"row_version":row_version,"application_id":application,"target_name":name,
                "incoming_name":script.name,"script_type":kind}));
            Some(ExistingScript { id, row_version })
        } else {
            if !seen_names.insert((application, normalized_name.clone())) {
                return Err(duplicate_target());
            }
            None
        };
        slots.push(ImportSlot {
            application,
            normalized_name,
            existing,
        });
    }
    if confirmed != prepared.selection.confirmed_overwrites {
        return Err(Error::detailed(
            409,
            "archive_overwrite_confirmation_required",
            "Confirm these exact targets and versions; previous confirmation may be stale",
            json!({"overwrites":warnings}),
        ));
    }
    Ok(slots)
}

fn duplicate_target() -> Error {
    Error::maa(
        422,
        "archive_duplicate_target",
        "Multiple scripts target one slot",
    )
}
