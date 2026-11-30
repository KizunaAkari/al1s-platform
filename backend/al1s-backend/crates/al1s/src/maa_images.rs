use std::{io::Cursor, time::Duration};

use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::io::{self, AsyncWrite};
use uuid::Uuid;

use crate::{
    maa_archive::{imports::FINALIZE_LOCK, schedule_resource_gc},
    quick_tests::Error,
    storage::{ArtifactError, Storage},
};

pub(crate) const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MIME: &str = "image/png";
const INVALID_PNG: Error = Error::maa(422, "invalid_png", "A valid single-frame PNG is required");
const STORAGE_UNAVAILABLE: Error = Error::maa(
    502,
    "image_storage_unavailable",
    "PNG storage is unavailable",
);
const UPLOAD_MISMATCH: Error = Error::maa(
    502,
    "image_upload_mismatch",
    "Uploaded PNG checksum does not match",
);
const READ_MISMATCH: Error = Error::maa(
    502,
    "image_checksum_mismatch",
    "Stored image checksum mismatch",
);
const SCRIPT_MISSING: Error = Error::maa(404, "script_not_found", "Script was not found");
const IMAGE_UNAVAILABLE: Error = Error::maa(404, "image_not_found", "Image is not available");

type ReadyBlob = (Uuid, String, i64, String);

pub(crate) async fn upload(
    pool: &PgPool,
    storage: &Storage,
    script: Uuid,
    body: Vec<u8>,
) -> Result<Value, Error> {
    let (body, (width, height)) = validate(body).await?;
    let digest = format!("{:x}", Sha256::digest(&body));
    let size = body.len() as i64;
    let id = Uuid::new_v4();
    let key = format!("maa/editor/{}.png", Uuid::new_v4());

    let mut tx = pool.begin().await?;
    require_script(&mut tx, script).await?;
    if let Some(existing) = find_ready(&mut tx, &digest).await? {
        tx.commit().await?;
        return resource_body(existing, width, height);
    }
    sqlx::query(
        "INSERT INTO blob_objects(id,sha256,size_bytes,media_type,object_key,status,row_version)
        VALUES ($1,$2,$3,'image/png',$4,'pending',1)",
    )
    .bind(id)
    .bind(&digest)
    .bind(size)
    .bind(&key)
    .execute(&mut *tx)
    .await?;
    if schedule_resource_gc(&mut tx, &[id], Utc::now() + TimeDelta::hours(24)).await? != 1 {
        return Err(Error::maa(
            409,
            "image_staging_failed",
            "Could not schedule staging cleanup",
        ));
    }
    tx.commit().await?;

    let (actual, media) = storage
        .put_and_head(&key, MIME, body)
        .await
        .map_err(|_| STORAGE_UNAVAILABLE)?;
    if actual != Some(size)
        || media.as_deref().and_then(|value| value.split(';').next()) != Some(MIME)
    {
        return Err(Error::maa(
            502,
            "image_upload_mismatch",
            "Uploaded PNG metadata does not match",
        ));
    }
    copy_verified(
        storage,
        &key,
        size,
        &digest,
        &mut io::sink(),
        UPLOAD_MISMATCH,
    )
    .await?;

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(FINALIZE_LOCK)
        .execute(&mut *tx)
        .await?;
    require_script(&mut tx, script).await?;
    let ready = if let Some(existing) = find_ready(&mut tx, &digest).await? {
        existing
    } else {
        sqlx::query_as::<_,ReadyBlob>("UPDATE blob_objects SET status='ready',ready_at=$2,row_version=row_version+1
          WHERE id=$1 AND row_version=1 AND status='pending' RETURNING id,sha256,size_bytes,media_type")
            .bind(id).bind(Utc::now()).fetch_optional(&mut *tx).await?
            .ok_or(Error::maa(409,"image_staging_expired","Upload reservation expired"))?
    };
    let response = resource_body(ready, width, height)?;
    tx.commit().await?;
    Ok(response)
}

pub(crate) async fn read(
    pool: &PgPool,
    storage: &Storage,
    script: Uuid,
    version: Uuid,
    blob: Uuid,
) -> Result<Vec<u8>, Error> {
    let mut tx = pool.begin().await?;
    require_script(&mut tx, script).await?;
    let (referenced,digest,size,media,key)=sqlx::query_as::<_,(bool,Option<String>,Option<i64>,Option<String>,Option<String>)>(
        "WITH link AS (SELECT r.blob_id FROM maa_script_version_blobs r JOIN maa_script_versions v ON v.id=r.script_version_id
           WHERE v.script_id=$1 AND v.id=$2 AND r.blob_id=$3)
         SELECT (link.blob_id IS NOT NULL),b.sha256,b.size_bytes,b.media_type,b.object_key
           FROM (VALUES (1)) AS result(dummy) LEFT JOIN link ON true
           LEFT JOIN blob_objects b ON b.id=link.blob_id AND b.status='ready' LIMIT 1")
        .bind(script).bind(version).bind(blob).fetch_one(&mut *tx).await?;
    if !referenced {
        return Err(Error::maa(
            404,
            "image_not_found",
            "Image is not in this script version",
        ));
    }
    let (Some(digest), Some(size), Some(media), Some(key)) = (digest, size, media, key) else {
        return Err(IMAGE_UNAVAILABLE);
    };
    if media != MIME || !(1..=MAX_IMAGE_BYTES as i64).contains(&size) {
        return Err(Error::maa(
            422,
            "unsupported_image",
            "Resource is not a bounded PNG",
        ));
    }
    tx.commit().await?;

    let mut body = Vec::with_capacity(size as usize);
    copy_verified(storage, &key, size, &digest, &mut body, READ_MISMATCH).await?;
    validate(body).await.map(|(body, _)| body)
}

async fn copy_verified(
    storage: &Storage,
    key: &str,
    size: i64,
    digest: &str,
    writer: &mut (impl AsyncWrite + Unpin),
    mismatch: Error,
) -> Result<(), Error> {
    tokio::time::timeout(
        Duration::from_secs(30),
        storage.copy_verified_object(key, size, digest, writer),
    )
    .await
    .map_err(|_| STORAGE_UNAVAILABLE)?
    .map_err(|failure| match failure {
        ArtifactError::Mismatch(_) => mismatch,
        _ => STORAGE_UNAVAILABLE,
    })
}

async fn require_script(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<(), Error> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM maa_scripts WHERE id=$1 AND deleted_at IS NULL FOR SHARE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(SCRIPT_MISSING)?;
    Ok(())
}

async fn find_ready(
    tx: &mut Transaction<'_, Postgres>,
    digest: &str,
) -> Result<Option<ReadyBlob>, sqlx::Error> {
    sqlx::query_as::<_,ReadyBlob>("SELECT id,sha256,size_bytes,media_type FROM blob_objects WHERE sha256=$1 AND status='ready' FOR SHARE")
        .bind(digest).fetch_optional(&mut **tx).await
}

fn resource_body(
    (id, digest, size, media): ReadyBlob,
    width: u32,
    height: u32,
) -> Result<Value, Error> {
    if media != MIME {
        return Err(Error::maa(
            409,
            "image_metadata_conflict",
            "Resource media type is inconsistent",
        ));
    }
    Ok(
        json!({"resource":{"$blob":id,"sha256":digest,"size_bytes":size,"media_type":MIME},"width":width,"height":height}),
    )
}

async fn validate(body: Vec<u8>) -> Result<(Vec<u8>, (u32, u32)), Error> {
    tokio::task::spawn_blocking(move || {
        let dimensions = validate_png(&body)?;
        Ok((body, dimensions))
    })
    .await
    .map_err(|_| Error::maa(500, "image_validation_failed", "PNG validation failed"))?
}

pub(crate) fn validate_png(body: &[u8]) -> Result<(u32, u32), Error> {
    if body.is_empty() || body.len() > MAX_IMAGE_BYTES {
        return Err(Error::maa(
            422,
            "invalid_image_size",
            "PNG must be between 1 byte and 16 MiB",
        ));
    }
    let mut options = png::DecodeOptions::default();
    options.set_ignore_checksums(false);
    options.set_skip_ancillary_crc_failures(false);
    let mut decoder = png::Decoder::new_with_options(Cursor::new(body), options);
    let header = decoder.read_header_info().map_err(|_| INVALID_PNG)?;
    let (width, height) = (header.width, header.height);
    if width == 0
        || height == 0
        || width.max(height) > 8192
        || u64::from(width) * u64::from(height) > 16_777_216
    {
        return Err(INVALID_PNG);
    }
    let mut reader = decoder.read_info().map_err(|_| INVALID_PNG)?;
    if reader.info().animation_control().is_some_and(|animation| {
        animation.num_frames != 1 || reader.info().frame_control().is_none()
    }) {
        return Err(INVALID_PNG);
    }
    while reader.next_row().map_err(|_| INVALID_PNG)?.is_some() {}
    reader.finish().map_err(|_| INVALID_PNG)?;
    Ok((width, height))
}
