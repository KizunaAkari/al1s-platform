mod admission;
pub(crate) mod imports;
mod input;
mod prepare;
mod publication;
mod reader;
mod resources;
mod snapshot;
pub(crate) mod submission;
mod wire;

pub(crate) use resources::schedule as schedule_resource_gc;

use std::{collections::HashMap, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::{
    quick_tests::Error,
    storage::{Storage, StorageError},
    terminal_blobs::RANGE_LIMIT,
};

pub(crate) enum Selection {
    Script { id: Uuid, version: Uuid },
    Strategy(Uuid),
}

pub(crate) async fn export(
    pool: &PgPool,
    storage: &Storage,
    selection: Selection,
    permit: OwnedSemaphorePermit,
) -> Result<Vec<u8>, Error> {
    let work = async move {
        let plan = snapshot::load(pool, selection).await?;
        let scripts = documents(
            storage,
            plan.scripts,
            plan.resources,
            plan.references,
            &plan.package,
            &plan.display_name,
        )
        .await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            wire::encode(scripts, plan.strategy, Utc::now())
        })
        .await
        .map_err(|_| Error::maa(500, "archive_export_failed", "Archive export failed"))?
    };
    tokio::time::timeout(Duration::from_secs(180), work)
        .await
        .map_err(|_| Error::maa(504, "archive_export_timeout", "Archive export timed out"))?
}

async fn documents(
    storage: &Storage,
    scripts: Vec<snapshot::Version>,
    blobs: Vec<snapshot::Blob>,
    mut references: HashMap<Uuid, Vec<snapshot::Reference>>,
    package: &str,
    display_name: &str,
) -> Result<Vec<wire::Script>, Error> {
    let mut resources = HashMap::with_capacity(blobs.len());
    for blob in blobs {
        wire::mime_suffix(&blob.media_type)?;
        let mut body = Vec::with_capacity(blob.bytes as usize);
        for start in (0..blob.bytes).step_by(RANGE_LIMIT) {
            let end = (start + RANGE_LIMIT as i64).min(blob.bytes) - 1;
            let part =
                storage
                    .get_range(&blob.key, start, end)
                    .await
                    .map_err(|error| match error {
                        StorageError::Unavailable => Error::maa(
                            502,
                            "archive_resource_unavailable",
                            "Export resource is unavailable",
                        ),
                        StorageError::Rejected => {
                            Error::maa(502, "archive_resource_mismatch", "Resource was truncated")
                        }
                    })?;
            body.extend_from_slice(&part);
        }
        if wire::sha256(&body) != blob.hash {
            return Err(Error::maa(
                502,
                "archive_resource_mismatch",
                "Resource checksum differs",
            ));
        }
        resources.insert(
            blob.id,
            format!("data:{};base64,{}", blob.media_type, STANDARD.encode(&body)),
        );
    }

    let mut expanded = 0;
    scripts
        .into_iter()
        .map(|script| {
            let mut document = script.document;
            let canonical = al1s_maa::canonical_json(&document);
            if wire::sha256(canonical.as_bytes()) != script.hash {
                return Err(Error::maa(
                    409,
                    "archive_manifest_mismatch",
                    "Immutable script checksum differs",
                ));
            }
            let mut document_size = canonical.len() + 1;
            for reference in references.remove(&script.id).unwrap_or_default() {
                if !reference.pointer.starts_with('/') {
                    return Err(Error::detailed(
                        422,
                        "invalid_json_pointer",
                        "JSON Pointer must start with '/'",
                        serde_json::json!({"pointer":reference.pointer}),
                    ));
                }
                let value = document.pointer_mut(&reference.pointer).ok_or_else(|| {
                    Error::detailed(
                        422,
                        "missing_json_pointer",
                        "JSON Pointer does not exist",
                        serde_json::json!({"pointer":reference.pointer}),
                    )
                })?;
                let inline = resources
                    .get(&reference.blob)
                    .ok_or(snapshot::RESOURCE_MISSING)?;
                document_size =
                    document_size - al1s_maa::canonical_json(value).len() + inline.len() + 2;
                if document_size > wire::MAX_DOCUMENT
                    || expanded + document_size > wire::MAX_EXPANDED
                {
                    return Err(wire::INVALID);
                }
                *value = Value::String(inline.clone());
            }
            expanded += document_size;
            if document_size > wire::MAX_DOCUMENT || expanded > wire::MAX_EXPANDED {
                return Err(wire::INVALID);
            }
            Ok(wire::Script {
                id: script.script_id,
                name: script.name,
                package: package.to_owned(),
                display_name: display_name.to_owned(),
                document,
            })
        })
        .collect()
}
