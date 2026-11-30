use std::{io::Cursor, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::{
    maa_archive::{imports::FINALIZE_LOCK, schedule_resource_gc},
    maa_images::MAX_IMAGE_BYTES,
    storage::{ArtifactError, Storage},
};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/lineup_upload_image.rs"]
mod tests;

#[derive(Debug)]
pub(crate) enum Error {
    Invalid(&'static str, &'static str),
    Database(sqlx::Error),
    Storage,
    Worker,
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

pub(crate) const SIZE: Error = Error::Invalid("lineup_image_size", "图片不得超过 16 MiB");
const INVALID: Error = Error::Invalid(
    "lineup_image_invalid",
    "需要有效的 PNG/JPEG。最多 1600 万像素",
);
const EXPIRED: Error = Error::Invalid("lineup_image_expired", "图片上传已过期。请重试");

pub(crate) async fn upload(
    pool: &PgPool,
    storage: &Storage,
    catalog: &str,
    name: &str,
    body: Vec<u8>,
) -> Result<Value, Error> {
    let (png, width, height) = tokio::task::spawn_blocking(move || normalize(&body))
        .await
        .map_err(|_| Error::Worker)??;
    let digest = format!("{:x}", Sha256::digest(&png));
    let name = match crate::unicode::strip(name) {
        "" => "战报图片",
        value => value,
    };
    let mut tx = pool.begin().await?;
    if let Some(blob) = find_ready(&mut tx, &digest).await? {
        let record = insert_record(&mut tx, blob, catalog, name, width, height).await?;
        tx.commit().await?;
        return Ok(record);
    }
    let blob = Uuid::new_v4();
    let key = format!("lineup/{blob}.png");
    let size = png.len() as i64;
    sqlx::query(
        "INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,row_version)
         VALUES ($1,$2,$3,'image/png',$4,'pending',1)",
    )
    .bind(blob)
    .bind(&digest)
    .bind(size)
    .bind(&key)
    .execute(&mut *tx)
    .await?;
    if schedule_resource_gc(&mut tx, &[blob], Utc::now() + TimeDelta::hours(24)).await? != 1 {
        return Err(Error::Worker);
    }
    tx.commit().await?;

    storage
        .put_object(&key, "image/png", png)
        .await
        .map_err(|_| Error::Storage)?;
    tokio::time::timeout(
        Duration::from_secs(30),
        storage.copy_verified_object(&key, size, &digest, &mut tokio::io::sink()),
    )
    .await
    .map_err(|_| Error::Storage)?
    .map_err(|error| match error {
        ArtifactError::Mismatch(_) => {
            Error::Invalid("lineup_image_integrity", "图片存储校验失败。请重试")
        }
        _ => Error::Storage,
    })?;

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(FINALIZE_LOCK)
        .execute(&mut *tx)
        .await?;
    let ready = match find_ready(&mut tx, &digest).await? {
        Some(existing) => existing,
        None => sqlx::query_scalar::<_, Uuid>(
            "UPDATE blob_objects SET status='ready',ready_at=$2,row_version=row_version+1
             WHERE id=$1 AND row_version=1 AND status='pending' RETURNING id",
        )
        .bind(blob)
        .bind(Utc::now())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(EXPIRED)?,
    };
    let record = insert_record(&mut tx, ready, catalog, name, width, height).await?;
    tx.commit().await?;
    Ok(record)
}

async fn find_ready(
    tx: &mut Transaction<'_, Postgres>,
    digest: &str,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM blob_objects WHERE sha256=$1 AND status='ready' FOR SHARE")
        .bind(digest)
        .fetch_optional(&mut **tx)
        .await
}

async fn insert_record(
    tx: &mut Transaction<'_, Postgres>,
    blob: Uuid,
    catalog: &str,
    name: &str,
    width: u32,
    height: u32,
) -> Result<Value, sqlx::Error> {
    let id = Uuid::new_v4();
    let created_at = sqlx::query_scalar::<_, DateTime<Utc>>(
        "INSERT INTO lineup_recognitions
           (id,blob_id,catalog_version,name,width,height,created_at,row_version)
         VALUES ($1,$2,$3,$4,$5,$6,$7,1) RETURNING created_at",
    )
    .bind(id)
    .bind(blob)
    .bind(catalog)
    .bind(name)
    .bind(width as i32)
    .bind(height as i32)
    .bind(Utc::now())
    .fetch_one(&mut **tx)
    .await?;
    Ok(json!({
        "id": id, "name": name, "width": width, "height": height,
        "catalog_version": catalog, "created_at": created_at, "task_id": null,
        "row_version": 1, "review": null, "retry_source_record_id": null,
        "state": "uploaded", "result": null, "error_code": null, "annotation": null,
        "attention_reason": "none", "needs_attention": false, "usable_result": null,
    }))
}

pub(super) fn normalize(body: &[u8]) -> Result<(Vec<u8>, u32, u32), Error> {
    if body.is_empty() || body.len() > MAX_IMAGE_BYTES {
        return Err(SIZE);
    }
    let mut reader = ImageReader::new(Cursor::new(body))
        .with_guessed_format()
        .map_err(|_| INVALID)?;
    match reader.format() {
        Some(ImageFormat::Png) => {
            let mut decoder = png::Decoder::new(Cursor::new(body));
            let header = decoder.read_header_info().map_err(|_| INVALID)?;
            valid_dimensions(header.width, header.height)?;
            let png = decoder.read_info().map_err(|_| INVALID)?;
            if png.info().animation_control().is_some_and(|animation| {
                animation.num_frames != 1 || png.info().frame_control().is_none()
            }) {
                return Err(INVALID);
            }
        }
        Some(ImageFormat::Jpeg) => (),
        _ => return Err(INVALID),
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(160 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|_| INVALID)?;
    let (width, height) = decoder.dimensions();
    valid_dimensions(width, height)?;
    let orientation = decoder.orientation().map_err(|_| INVALID)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|_| INVALID)?;
    image.apply_orientation(orientation);
    let rgb = match image {
        DynamicImage::ImageLuma16(gray) => {
            // Pillow's I;16 to RGB conversion clamps these grayscale samples.
            image::ImageBuffer::from_fn(gray.width(), gray.height(), |x, y| {
                image::Rgb([gray.get_pixel(x, y)[0].min(255) as u8; 3])
            })
        }
        // Pillow keeps the high byte of each channel for the other 16-bit PNG modes.
        DynamicImage::ImageLumaA16(gray) => {
            image::ImageBuffer::from_fn(gray.width(), gray.height(), |x, y| {
                image::Rgb([(gray.get_pixel(x, y)[0] >> 8) as u8; 3])
            })
        }
        DynamicImage::ImageRgb16(rgb) => {
            image::ImageBuffer::from_fn(rgb.width(), rgb.height(), |x, y| {
                image::Rgb(rgb.get_pixel(x, y).0.map(|channel| (channel >> 8) as u8))
            })
        }
        DynamicImage::ImageRgba16(rgba) => {
            image::ImageBuffer::from_fn(rgba.width(), rgba.height(), |x, y| {
                let [r, g, b, _] = rgba.get_pixel(x, y).0;
                image::Rgb([r, g, b].map(|channel| (channel >> 8) as u8))
            })
        }
        other => other.into_rgb8(),
    };
    let (width, height) = rgb.dimensions();
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Default, FilterType::Adaptive)
        .write_image(rgb.as_raw(), width, height, ExtendedColorType::Rgb8)
        .map_err(|_| INVALID)?;
    if png.len() > MAX_IMAGE_BYTES {
        return Err(INVALID);
    }
    Ok((png, width, height))
}

fn valid_dimensions(width: u32, height: u32) -> Result<(), Error> {
    if width == 0
        || height == 0
        || width.max(height) > 8192
        || u64::from(width) * u64::from(height) > 16_000_000
    {
        return Err(INVALID);
    }
    Ok(())
}
