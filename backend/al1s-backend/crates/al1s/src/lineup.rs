use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sqlx::{Executor, PgPool, Postgres};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::{
    maa_images::MAX_IMAGE_BYTES,
    storage::{ArtifactError, Storage},
};

pub(crate) mod labels;
pub(crate) mod records;
mod results;
pub(crate) mod submission;
pub(crate) mod uploads;
pub(crate) mod workspace;

pub(crate) const CAPABILITY: &str = "lineup-recognition-v1";
pub(crate) const MODEL_VERSION: &str = "lineup-portrait-yolov8n-ppocrv5-v4";

#[derive(Deserialize, Serialize)]
pub(crate) struct Catalog {
    pub version: String,
    pub students: Vec<Student>,
    #[serde(skip)]
    directory: PathBuf,
    #[serde(skip)]
    aliases_by_id: HashMap<i64, Vec<String>>,
    #[serde(skip)]
    ids_by_alias: HashMap<String, Vec<i64>>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Student {
    pub id: i64,
    name: String,
    aliases: Vec<String>,
}

pub(crate) fn asset_directory() -> PathBuf {
    let packaged = Path::new("/app/al1s/lineup/assets");
    if packaged.is_dir() {
        return packaged.to_path_buf();
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../al1s/lineup/assets")
}

impl Catalog {
    pub(crate) fn load(directory: &Path) -> Result<Self, &'static str> {
        let bytes = std::fs::read(directory.join("catalog.json"))
            .map_err(|_| "cannot read Lineup catalog")?;
        let mut catalog: Self =
            serde_json::from_slice(&bytes).map_err(|_| "invalid Lineup catalog")?;
        catalog.directory = directory.to_path_buf();
        for student in &catalog.students {
            let aliases = student
                .aliases
                .iter()
                .map(|name| normalized_name(name))
                .collect::<Vec<_>>();
            for alias in &aliases {
                catalog
                    .ids_by_alias
                    .entry(alias.clone())
                    .or_default()
                    .push(student.id);
            }
            catalog.aliases_by_id.insert(student.id, aliases);
        }
        Ok(catalog)
    }

    pub(crate) fn has_student(&self, id: i64) -> bool {
        self.aliases_by_id.contains_key(&id)
    }

    pub(crate) fn portrait_file(&self, id: i64) -> PathBuf {
        self.directory.join("portraits").join(format!("{id}.webp"))
    }

    fn ambiguous(&self, image_id: Option<i64>, text: &str) -> Vec<i64> {
        let text_alias = (!text.is_empty()).then(|| normalized_name(text));
        let portrait_aliases = image_id
            .and_then(|id| self.aliases_by_id.get(&id))
            .into_iter()
            .flatten();
        let ids: BTreeSet<_> = text_alias
            .iter()
            .chain(portrait_aliases)
            .filter_map(|alias| self.ids_by_alias.get(alias))
            .flatten()
            .copied()
            .collect();
        if (2..=6).contains(&ids.len()) {
            ids.into_iter().collect()
        } else {
            Vec::new()
        }
    }
}

fn normalized_name(name: &str) -> String {
    let chars = name
        .nfkc()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(c, '(' | ')' | '[' | ']' | '·' | '・' | '\u{1c}'..='\u{1f}')
        })
        .collect::<String>();
    crate::unicode::casefold(&chars)
}

#[derive(Serialize)]
pub(crate) struct Terminal {
    terminal_id: Uuid,
    display_name: String,
    available: bool,
    reason: Option<&'static str>,
}

pub(crate) async fn terminals<'e>(
    connection: impl Executor<'e, Database = Postgres>,
) -> Result<Vec<Terminal>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (Uuid, String, bool, bool, bool)>(
        "SELECT t.id,t.display_name,t.service_status='online',t.acceptance_status='accepting',
                COALESCE(p.provider_keys ? $1, false)
         FROM terminals t LEFT JOIN terminal_capability_profiles p
           ON p.id=t.current_capability_profile_id
         WHERE t.deleted_at IS NULL AND t.terminal_type='linux'
         ORDER BY t.display_name,t.id LIMIT 100",
    )
    .bind(CAPABILITY)
    .fetch_all(connection)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(terminal_id, display_name, online, accepting, installed)| {
                let reason = if !online {
                    Some("终端离线")
                } else if !accepting {
                    Some("终端暂停接收任务")
                } else if !installed {
                    Some("终端尚未安装阵容识别模型与资料")
                } else {
                    None
                };
                Terminal {
                    terminal_id,
                    display_name,
                    available: reason.is_none(),
                    reason,
                }
            },
        )
        .collect())
}

pub(crate) async fn record_exists(pool: &PgPool, record: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM lineup_recognitions WHERE id=$1)")
        .bind(record)
        .fetch_one(pool)
        .await
}

pub(crate) enum ImageError {
    RecordMissing,
    ImageMissing,
    InvalidImage,
    Integrity,
    Storage,
    Database(sqlx::Error),
}

pub(crate) async fn read_image(
    pool: &PgPool,
    storage: &Storage,
    record: Uuid,
) -> Result<Vec<u8>, ImageError> {
    let (digest, size, media, key) =
        sqlx::query_as::<_, (Option<String>, Option<i64>, Option<String>, Option<String>)>(
            "SELECT b.sha256,b.size_bytes,b.media_type,b.object_key
         FROM lineup_recognitions r LEFT JOIN blob_objects b ON b.id=r.blob_id AND b.status='ready'
         WHERE r.id=$1",
        )
        .bind(record)
        .fetch_optional(pool)
        .await
        .map_err(ImageError::Database)?
        .ok_or(ImageError::RecordMissing)?;
    let (Some(digest), Some(size), Some(media), Some(key)) = (digest, size, media, key) else {
        return Err(ImageError::ImageMissing);
    };
    if media != "image/png" || !(1..=MAX_IMAGE_BYTES as i64).contains(&size) {
        return Err(ImageError::InvalidImage);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    tokio::time::timeout(
        Duration::from_secs(30),
        storage.copy_verified_object(&key, size, &digest, &mut bytes),
    )
    .await
    .map_err(|_| ImageError::Storage)?
    .map_err(|error| match error {
        ArtifactError::Mismatch(_) => ImageError::Integrity,
        _ => ImageError::Storage,
    })?;
    Ok(bytes)
}
