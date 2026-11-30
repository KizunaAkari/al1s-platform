use std::{
    collections::BTreeMap,
    io::{Cursor, Read, Seek},
};

use axum::body::Bytes;
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    admission::{self, Ticket},
    imports,
    input::{Intake, MAX_STORED, MAX_UPLOAD},
    prepare::{PreparedArchive, PreparedScript, Selection},
    publication::{self, IMPORT_FAILED},
    resources::{self, Pending},
};
use crate::{
    maa_catalog::timestamp,
    quick_tests::Error,
    storage::{ArtifactError, Storage},
    unicode::strip,
};

pub(crate) const MAX_UPLOAD_BYTES: usize = MAX_UPLOAD as usize;
const MUTATION: &str = "maa.imports.create";

pub(crate) struct Accepted<R> {
    pub id: Uuid,
    work: Option<Work<R>>,
}

struct Work<R> {
    prepared: PreparedArchive<R>,
    docs: Vec<PreparedScript>,
    ticket: Ticket,
}

impl<R: Read + Seek + Send + Sync + 'static> Accepted<R> {
    pub(crate) fn replayed(&self) -> bool {
        self.work.is_none()
    }

    pub(crate) async fn finish(
        self,
        pool: &PgPool,
        storage: &Storage,
        correlation: Uuid,
        shutdown: &CancellationToken,
    ) -> Result<(), Error> {
        let Some(work) = self.work else {
            return Ok(());
        };
        let mut pending = Pending::new();
        let logical = work.prepared.logical_sha256.clone();
        let ticket = work.ticket;
        let result = async {
            if shutdown.is_cancelled() {
                return Err(imports::INTERRUPTED);
            }
            publication::check(pool, &ticket).await?;
            pending = resources::reserve(pool, &work.prepared.archive.resources).await?;
            let prepared = resources::upload(storage, work.prepared, &pending, shutdown).await?;
            if shutdown.is_cancelled() {
                return Err(imports::INTERRUPTED);
            }
            publication::finish(pool, &prepared, work.docs, &pending, &ticket, correlation).await
        }
        .await;
        if let Err(error) = result {
            publication::fail(pool, &logical, &pending, &ticket, correlation, &error).await?;
            return Err(match error {
                Error::Database(_) => IMPORT_FAILED,
                error => error,
            });
        }
        Ok(())
    }
}

pub(crate) async fn upload(
    pool: &PgPool,
    body: Bytes,
    selection: Selection,
) -> Result<Accepted<Cursor<Bytes>>, Error> {
    accept(pool, Cursor::new(body), Intake::Upload, selection).await
}

pub(crate) fn upload_selection(header: Option<&str>) -> Result<Selection, Error> {
    Selection::from_header(header)
}

async fn accept<R: Read + Seek + Send + Sync + 'static>(
    pool: &PgPool,
    reader: R,
    mode: Intake,
    selection: Selection,
) -> Result<Accepted<R>, Error> {
    let (prepared, docs) = tokio::task::spawn_blocking(move || {
        let mut prepared = PreparedArchive::open(reader, mode, selection)?;
        let docs = publication::documents(&mut prepared)?;
        Ok::<_, Error>((prepared, docs))
    })
    .await
    .map_err(|_| IMPORT_FAILED)??;
    let ticket = admission::start(pool, &prepared).await?;
    let id = ticket.id;
    Ok(Accepted {
        id,
        work: (!ticket.replayed).then_some(Work {
            prepared,
            docs,
            ticket,
        }),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredRequest {
    archive_blob_id: Uuid,
    #[serde(default)]
    target_applications: BTreeMap<String, Uuid>,
    #[serde(default)]
    confirmed_overwrites: BTreeMap<Uuid, i64>,
}

pub(crate) struct StoredReply {
    pub status: u16,
    pub replayed: bool,
    pub body: Value,
}

pub(crate) async fn stored(
    pool: &PgPool,
    storage: &Storage,
    request: StoredRequest,
    key: &str,
    correlation: Uuid,
    shutdown: &CancellationToken,
) -> Result<StoredReply, Error> {
    let key = strip(key);
    if !(1..=128).contains(&key.chars().count()) {
        return Err(Error::maa(
            422,
            "invalid_idempotency_key",
            "Idempotency key must contain 1 to 128 characters",
        ));
    }
    let selection = Selection {
        target_applications: request.target_applications,
        confirmed_overwrites: request.confirmed_overwrites,
    };
    selection.validate()?;
    let hash = al1s_maa::manifest_hash(&json!({"archive_blob_id":request.archive_blob_id,
        "target_applications":selection.target_applications,"confirmed_overwrites":selection.confirmed_overwrites}));
    // Match the legacy advisory key but hold only a session lock during object I/O.
    // Detaching prevents a cancelled request from returning a locked socket to the pool.
    let mut lock = pool.acquire().await?.detach();
    sqlx::query("SELECT pg_advisory_lock(hashtextextended($1,0))")
        .bind(format!("{MUTATION}\u{1f}{key}"))
        .execute(&mut lock)
        .await?;
    if let Some((previous, status, mut body)) = sqlx::query_as::<_, (String, i32, Value)>(
        "SELECT request_hash,response_status,response_body
        FROM maa_mutation_receipts WHERE operation=$1 AND idempotency_key=$2",
    )
    .bind(MUTATION)
    .bind(key)
    .fetch_optional(&mut lock)
    .await?
    {
        if previous != hash {
            return Err(Error::maa(
                409,
                "idempotency_key_conflict",
                "Idempotency key was already used for a different request",
            ));
        }
        normalize_times(&mut body);
        return Ok(StoredReply {
            status: status as u16,
            replayed: true,
            body,
        });
    }
    let (digest, size, media, object) = sqlx::query_as::<_, (String, i64, String, String)>(
        "SELECT sha256,size_bytes,media_type,object_key
        FROM blob_objects WHERE id=$1 AND status='ready'",
    )
    .bind(request.archive_blob_id)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::maa(
        409,
        "archive_blob_not_ready",
        "Archive Blob does not exist or is not ready",
    ))?;
    if !matches!(
        media.as_str(),
        "application/octet-stream" | "application/x-zip-compressed" | "application/zip"
    ) {
        return Err(Error::detailed(
            422,
            "invalid_archive_media_type",
            "Archive Blob must use a supported ZIP media type",
            json!({"media_type":media}),
        ));
    }
    if !(1..=MAX_STORED as i64).contains(&size) {
        return Err(Error::detailed(
            422,
            "invalid_archive_blob_size",
            "Archive Blob size is outside the controlled import limit",
            json!({"size_bytes":size,"maximum_bytes":MAX_STORED}),
        ));
    }
    let file = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return Err(imports::INTERRUPTED),
        file = storage.fetch_import_archive(&object, size, &digest) => file,
    }
    .map_err(|error| match error {
        ArtifactError::ObjectMissing => Error::maa(
            409,
            "archive_blob_missing",
            "Archive Blob catalog entry has no object-store payload",
        ),
        ArtifactError::Mismatch(_) => Error::maa(
            409,
            "archive_blob_integrity_mismatch",
            "Archive Blob payload does not match its catalog metadata",
        ),
        ArtifactError::Unavailable => Error::maa(
            502,
            "archive_resource_unavailable",
            "Script resource storage is unavailable",
        ),
    })?;
    let accepted = accept(pool, file, Intake::Stored, selection).await?;
    let id = accepted.id;
    let status = if accepted.replayed() { 200 } else { 201 };
    accepted
        .finish(pool, storage, correlation, shutdown)
        .await?;
    let body = imports::batch(pool, id).await?;
    let now = Utc::now();
    sqlx::query("INSERT INTO maa_mutation_receipts(id,operation,idempotency_key,request_hash,aggregate_type,
        aggregate_id,response_status,response_body,created_at,expires_at)
        VALUES (gen_random_uuid(),$1,$2,$3,'maa_import_batch',$4,$5,$6,$7,$8)")
        .bind(MUTATION).bind(key).bind(hash).bind(id).bind(i32::from(status)).bind(&body).bind(now).bind(now+TimeDelta::days(30))
        .execute(&mut lock).await?;
    Ok(StoredReply {
        status,
        replayed: false,
        body,
    })
}

fn normalize_times(body: &mut Value) {
    for key in ["created_at", "completed_at"] {
        if let Some(time) = body[key]
            .as_str()
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        {
            body[key] = json!(timestamp(time.with_timezone(&Utc), true));
        }
    }
}
