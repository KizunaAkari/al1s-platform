use std::{
    collections::{BTreeMap, HashSet},
    io::{Cursor, Write},
};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use super::{Catalog, ImageError, read_image, records};
use crate::storage::Storage;

pub(crate) enum Error {
    Missing,
    Invalid(&'static str, &'static str),
    Conflict(&'static str, &'static str),
    Database(sqlx::Error),
    Image(ImageError),
    Archive,
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Side {
    Attack,
    Defense,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Self::Attack => "attack",
            Self::Defense => "defense",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Portrait,
    Name,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::Name => "name",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Region {
    kind: Kind,
    #[serde(rename = "box")]
    bounds: [i64; 4],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    side: Side,
    index: i32,
    student_id: Option<i64>,
    #[serde(default)]
    regions: Vec<Region>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveAnnotation {
    expected_version: i64,
    #[serde(default)]
    teams: BTreeMap<Side, i32>,
    #[serde(default)]
    slots: Vec<Slot>,
}

impl SaveAnnotation {
    pub(crate) fn valid_shape(&self) -> bool {
        self.expected_version >= 0
            && self.slots.len() <= 12
            && self
                .slots
                .iter()
                .all(|slot| (0..=5).contains(&slot.index) && slot.regions.len() <= 2)
    }

    fn count(&self, side: Side) -> i32 {
        self.teams.get(&side).copied().unwrap_or(0)
    }

    fn status(&self, catalog: &Catalog, width: i32, height: i32) -> Result<&'static str, Error> {
        let invalid = |message| Error::Invalid("lineup_annotation_invalid", message);
        if self.teams.values().any(|count| !(1..=6).contains(count)) {
            return Err(invalid("每侧人数必须为 1 至 6"));
        }
        let mut seen = HashSet::new();
        let mut students = HashSet::new();
        let mut complete = !self.teams.is_empty();
        for slot in &self.slots {
            if slot.index >= self.count(slot.side) || !seen.insert((slot.side, slot.index)) {
                return Err(invalid("标注位置重复或不属于已有阵容"));
            }
            if let Some(id) = slot.student_id {
                if !catalog.has_student(id) || !students.insert((slot.side, id)) {
                    return Err(invalid("学生 ID 无效或侧内重复"));
                }
            }
            let mut kinds = HashSet::new();
            for region in &slot.regions {
                let [x, y, w, h] = region.bounds;
                if !kinds.insert(region.kind) || x < 0 || y < 0 || w <= 0 || h <= 0 {
                    return Err(invalid("区域重复或坐标无效"));
                }
                if w > i64::from(width) - x || h > i64::from(height) - y {
                    return Err(invalid("标注超出原图"));
                }
            }
            complete = complete && slot.student_id.is_some() && !slot.regions.is_empty();
        }
        Ok(
            if complete && seen.len() as i32 == self.teams.values().sum::<i32>() {
                "confirmed"
            } else {
                "draft"
            },
        )
    }
}

pub(crate) async fn save(
    pool: &PgPool,
    catalog: &Catalog,
    record: Uuid,
    input: SaveAnnotation,
) -> Result<Value, Error> {
    let mut tx = pool.begin().await?;
    let (width, height) = sqlx::query_as::<_, (i32, i32)>(
        "SELECT width,height FROM lineup_recognitions WHERE id=$1 FOR UPDATE",
    )
    .bind(record)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Missing)?;
    let previous =
        sqlx::query_scalar::<_, i32>("SELECT version FROM lineup_annotations WHERE record_id=$1")
            .bind(record)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or(0);
    if i64::from(previous) != input.expected_version {
        return Err(Error::Conflict(
            "lineup_annotation_conflict",
            "标注已被修改, 请重新读取后核对",
        ));
    }
    let status = input.status(catalog, width, height)?;
    sqlx::query("INSERT INTO lineup_annotations (record_id,version,state,attack_size,defense_size,updated_at)
        VALUES ($1,$2+1,$3,$4,$5,$6) ON CONFLICT (record_id) DO UPDATE SET version=EXCLUDED.version,
        state=EXCLUDED.state,attack_size=EXCLUDED.attack_size,defense_size=EXCLUDED.defense_size,updated_at=EXCLUDED.updated_at")
        .bind(record).bind(previous).bind(status).bind(input.count(Side::Attack)).bind(input.count(Side::Defense))
        .bind(Utc::now()).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM lineup_annotation_regions WHERE record_id=$1")
        .bind(record)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM lineup_annotation_slots WHERE record_id=$1")
        .bind(record)
        .execute(&mut *tx)
        .await?;
    if !input.slots.is_empty() {
        let mut slots = QueryBuilder::<Postgres>::new(
            "INSERT INTO lineup_annotation_slots (record_id,side,slot_index,student_id) ",
        );
        slots
            .push_values(&input.slots, |mut row, slot| {
                row.push_bind(record)
                    .push_bind(slot.side.name())
                    .push_bind(slot.index)
                    .push_bind(slot.student_id.map(|id| id as i32));
            })
            .build()
            .execute(&mut *tx)
            .await?;
    }
    let regions: Vec<_> = input
        .slots
        .iter()
        .flat_map(|slot| slot.regions.iter().map(move |region| (slot, region)))
        .collect();
    if !regions.is_empty() {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO lineup_annotation_regions (record_id,side,slot_index,kind,x,y,width,height) ",
        );
        query
            .push_values(regions, |mut row, (slot, region)| {
                row.push_bind(record)
                    .push_bind(slot.side.name())
                    .push_bind(slot.index)
                    .push_bind(region.kind.name());
                for coordinate in region.bounds {
                    row.push_bind(coordinate as i32);
                }
            })
            .build()
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE lineup_recognitions SET row_version=row_version+1 WHERE id=$1")
        .bind(record)
        .execute(&mut *tx)
        .await?;
    let detail = records::detail_in(&mut tx, catalog, record)
        .await?
        .ok_or(Error::Missing)?;
    let reason = super::results::attention(&detail);
    records::store_attention(&mut tx, &[record], &[reason]).await?;
    tx.commit().await?;
    Ok(detail)
}

#[derive(Deserialize)]
pub(crate) struct Review {
    pub expected_version: i64,
    pub student_ids: [Option<i64>; 12],
}

pub(crate) async fn review(
    pool: &PgPool,
    catalog: &Catalog,
    record: Uuid,
    review: Review,
) -> Result<Value, Error> {
    if review
        .student_ids
        .iter()
        .flatten()
        .any(|id| !catalog.has_student(*id))
    {
        return Err(Error::Invalid(
            "lineup_review_invalid",
            "请为十二个位置选择有效学生",
        ));
    }
    for slots in review.student_ids.chunks_exact(6) {
        let mut seen = HashSet::new();
        if slots.iter().flatten().any(|id| !seen.insert(id)) {
            return Err(Error::Invalid(
                "lineup_duplicate_student",
                "同一阵容不能重复选择同一个学生 ID",
            ));
        }
    }
    let mut tx = pool.begin().await?;
    let version = sqlx::query_scalar::<_, i32>(
        "SELECT row_version FROM lineup_recognitions WHERE id=$1 FOR UPDATE",
    )
    .bind(record)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Missing)?;
    let mut detail = records::detail_in(&mut tx, catalog, record)
        .await?
        .ok_or(Error::Missing)?;
    let result = &detail["result"];
    if detail["state"] != "success" || result.is_null() {
        return Err(Error::Conflict(
            "lineup_not_ready",
            "识别完成后才可保存核对结果",
        ));
    }
    for (index, id) in review.student_ids.iter().enumerate() {
        let side = if index < 6 { "attack" } else { "defense" };
        if id.is_some()
            && (result
                .get("teams")
                .and_then(Value::as_array)
                .is_some_and(|teams| !teams.iter().any(|team| team == side))
                || result["slots"][index]["present"].as_bool() == Some(false))
        {
            return Err(Error::Invalid(
                "lineup_side_absent",
                "不能为未提供的阵容添加学生",
            ));
        }
    }
    if i64::from(version) != review.expected_version {
        return Err(Error::Conflict(
            "lineup_version_conflict",
            "记录已变化。请刷新后重新核对",
        ));
    }
    let student_ids = json!(review.student_ids);
    let version = sqlx::query_scalar::<_, i32>(
        "UPDATE lineup_recognitions SET review=$2,row_version=row_version+1
        WHERE id=$1 RETURNING row_version",
    )
    .bind(record)
    .bind(&student_ids)
    .fetch_one(&mut *tx)
    .await?;
    detail["review"] = student_ids;
    detail["row_version"] = json!(version);
    let reason = super::results::attention(&detail);
    detail["attention_reason"] = json!(reason);
    detail["needs_attention"] = json!(reason != "none");
    records::store_attention(&mut tx, &[record], &[reason]).await?;
    tx.commit().await?;
    Ok(detail)
}

pub(crate) async fn export(
    pool: &PgPool,
    catalog: &Catalog,
    storage: &Storage,
    record: Uuid,
) -> Result<Vec<u8>, Error> {
    let detail = records::detail(pool, catalog, record)
        .await?
        .ok_or(Error::Missing)?;
    if detail["annotation"].is_null() {
        return Err(Error::Invalid("lineup_annotation_unsaved", "请先保存标注"));
    }
    let image = read_image(pool, storage, record)
        .await
        .map_err(Error::Image)?;
    tokio::task::spawn_blocking(move || archive(&detail, &image))
        .await
        .map_err(|_| Error::Archive)?
}

fn archive(detail: &Value, image: &[u8]) -> Result<Vec<u8>, Error> {
    let mut annotation = detail["annotation"].clone();
    let updated_at = annotation["updated_at"]
        .as_str()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .ok_or(Error::Archive)?;
    let timestamp = if updated_at.timestamp_subsec_micros() == 0 {
        "%Y-%m-%d %H:%M:%S%:z"
    } else {
        "%Y-%m-%d %H:%M:%S%.6f%:z"
    };
    annotation["updated_at"] = json!(updated_at.format(timestamp).to_string());
    let manifest = json!({"schema_version":1,"name":detail["name"],"width":detail["width"],"height":detail["height"],
        "image_sha256":format!("{:x}",Sha256::digest(image)),"catalog_version":detail["catalog_version"],"annotation":annotation});
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    zip.start_file("image.png", options)
        .map_err(|_| Error::Archive)?;
    zip.write_all(image).map_err(|_| Error::Archive)?;
    zip.start_file("annotation.json", options)
        .map_err(|_| Error::Archive)?;
    serde_json::to_writer_pretty(&mut zip, &manifest).map_err(|_| Error::Archive)?;
    Ok(zip.finish().map_err(|_| Error::Archive)?.into_inner())
}
