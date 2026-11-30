use std::{
    collections::{BTreeMap, HashMap},
    io::{Read, Seek},
};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::prepare::PreparedArchive;
use super::reader::Resource;
use crate::{
    quick_tests::Error,
    storage::{Storage, same_media_type},
};

pub(super) type Pending = BTreeMap<String, (Uuid, String)>;
const CHANGED: Error = Error::maa(
    409,
    "blob_state_conflict",
    "A script resource changed state concurrently",
);

pub(super) async fn reserve(
    pool: &PgPool,
    resources: &BTreeMap<String, Resource>,
) -> Result<Pending, Error> {
    if resources.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut tx = pool.begin().await?;
    let digests = resources.keys().cloned().collect::<Vec<_>>();
    let found = ready(&mut tx, &digests).await?;
    let mut pending = BTreeMap::new();
    let mut inserts = Vec::new();
    for (digest, resource) in resources {
        if found.contains_key(digest) {
            continue;
        }
        let id = Uuid::new_v4();
        let key = format!("maa/resources/sha256/{digest}/{}", Uuid::new_v4());
        inserts.push(json!({"id":id,"sha256":digest,"size_bytes":resource.size_bytes,"media_type":resource.media_type,"object_key":key}));
        pending.insert(digest.clone(), (id, key));
    }
    if !pending.is_empty() {
        sqlx::query("INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,row_version)
            SELECT id,sha256,size_bytes,media_type,object_key,'pending',1
            FROM jsonb_to_recordset($1) AS b(id uuid,sha256 text,size_bytes bigint,media_type text,object_key text)")
            .bind(json!(inserts)).execute(&mut *tx).await?;
        let ids = pending.values().map(|(id, _)| *id).collect::<Vec<_>>();
        if schedule(&mut tx, &ids, Utc::now() + TimeDelta::hours(24)).await? != ids.len() as u64 {
            return Err(Error::maa(
                409,
                "archive_staging_failed",
                "Could not reserve resource cleanup",
            ));
        }
    }
    tx.commit().await?;
    Ok(pending)
}

pub(super) async fn upload<R: Read + Seek + Send + 'static>(
    storage: &Storage,
    mut prepared: PreparedArchive<R>,
    pending: &Pending,
    shutdown: &CancellationToken,
) -> Result<PreparedArchive<R>, Error> {
    for (digest, (_, key)) in pending {
        if shutdown.is_cancelled() {
            return Err(super::imports::INTERRUPTED);
        }
        let media_type = prepared.archive.resources[digest].media_type.clone();
        let digest = digest.clone();
        let (next, body) = tokio::task::spawn_blocking(move || {
            let bytes = prepared.archive.resource(&digest);
            (prepared, bytes)
        })
        .await
        .map_err(|_| {
            Error::maa(
                500,
                "archive_import_failed",
                "Archive import failed before any script was published",
            )
        })?;
        prepared = next;
        let body = body?;
        if shutdown.is_cancelled() {
            return Err(super::imports::INTERRUPTED);
        }
        let expected_size = body.len() as i64;
        let (size, mime) = storage
            .put_and_head(key, &media_type, body)
            .await
            .map_err(|_| {
                Error::maa(
                    502,
                    "archive_resource_unavailable",
                    "Script resource storage is unavailable",
                )
            })?;
        if size != Some(expected_size)
            || !same_media_type(
                mime.as_deref().unwrap_or("application/octet-stream"),
                &media_type,
            )
        {
            return Err(Error::maa(
                502,
                "blob_upload_verification_failed",
                "Uploaded script resource metadata does not match the archive",
            ));
        }
    }
    Ok(prepared)
}

pub(super) async fn publish(
    tx: &mut Transaction<'_, Postgres>,
    resources: &BTreeMap<String, Resource>,
    pending: &Pending,
    now: DateTime<Utc>,
) -> Result<HashMap<String, Uuid>, Error> {
    if resources.is_empty() {
        return Ok(HashMap::new());
    }
    let digests = resources.keys().cloned().collect::<Vec<_>>();
    let found = ready(tx, &digests).await?;
    let (duplicates, new): (Vec<_>, Vec<_>) = pending
        .iter()
        .partition(|(digest, _)| found.contains_key(*digest));
    let promote = new.into_iter().map(|(_, (id, _))| *id).collect::<Vec<_>>();
    let duplicate = duplicates
        .into_iter()
        .map(|(_, (id, _))| *id)
        .collect::<Vec<_>>();
    if !promote.is_empty() {
        let count = sqlx::query(
            "UPDATE blob_objects SET status='ready',ready_at=$2,row_version=row_version+1
            WHERE id=ANY($1) AND status='pending' AND row_version=1",
        )
        .bind(&promote)
        .bind(now)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if count != promote.len() as u64 {
            return Err(CHANGED);
        }
    }
    if quarantine(tx, &duplicate, now).await? != duplicate.len() as u64 {
        return Err(CHANGED);
    }
    let result = ready(tx, &digests).await?;
    if result.len() != digests.len() {
        return Err(Error::maa(
            409,
            "required_resource_missing",
            "Not every archived resource is ready for script publication",
        ));
    }
    Ok(result)
}

pub(super) async fn quarantine(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[Uuid],
    now: DateTime<Utc>,
) -> Result<u64, Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    let changed = sqlx::query(
        "UPDATE blob_objects SET status='quarantined',row_version=row_version+1
        WHERE id=ANY($1) AND status='pending' AND row_version=1",
    )
    .bind(ids)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    schedule(tx, ids, now).await?;
    Ok(changed)
}

async fn ready(
    tx: &mut Transaction<'_, Postgres>,
    digests: &[String],
) -> Result<HashMap<String, Uuid>, sqlx::Error> {
    Ok(sqlx::query_as::<_,(String,Uuid)>("SELECT sha256,id FROM blob_objects WHERE sha256=ANY($1) AND status='ready' ORDER BY id FOR SHARE")
        .bind(digests).fetch_all(&mut **tx).await?.into_iter().collect())
}

pub(crate) async fn schedule(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[Uuid],
    when: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query("INSERT INTO gc_jobs(id,blob_id,status,attempt_count,available_at,row_version)
        SELECT gen_random_uuid(),id,'pending',0,$2,1 FROM blob_objects WHERE id=ANY($1) AND status IN ('pending','ready','quarantined','deleting')
        ON CONFLICT (blob_id) WHERE status IN ('pending','processing') DO UPDATE
        SET available_at=EXCLUDED.available_at,row_version=gc_jobs.row_version+1
        WHERE gc_jobs.status='pending' AND gc_jobs.available_at>EXCLUDED.available_at")
        .bind(ids).bind(when).execute(&mut **tx).await?.rows_affected())
}
