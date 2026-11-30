mod maa;
pub(crate) use maa::{candidate_recovery, quick_candidate};

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::control::Error as WorkError;
use super::materialize::Candidate;
use crate::{
    lineup::{CAPABILITY as LINEUP, MODEL_VERSION as LINEUP_MODEL},
    package::CapabilityRequirements,
};

pub(super) struct ResourceRef {
    pub blob_id: Uuid,
    pub key: String,
    pub role: String,
}

pub(super) struct Definition {
    pub revision: String,
    pub hash: String,
    pub manifest: Map<String, Value>,
    pub capability: CapabilityRequirements,
    pub blobs: Vec<ResourceRef>,
    pub application: Option<Uuid>,
}

impl Definition {
    fn new(
        revision: String,
        manifest: Value,
        capability: CapabilityRequirements,
        blobs: Vec<ResourceRef>,
        application: Option<Uuid>,
    ) -> Result<Self, sqlx::Error> {
        let hash = al1s_maa::manifest_hash(&manifest);
        let Value::Object(manifest) = manifest else {
            return Err(invalid("invalid frozen execution manifest"));
        };
        Ok(Self {
            revision,
            hash,
            manifest,
            capability,
            blobs,
            application,
        })
    }
}

pub(super) async fn resolve(
    pool: &PgPool,
    candidates: &[Candidate],
) -> Result<HashMap<Uuid, Arc<Definition>>, sqlx::Error> {
    let mut lineage = HashMap::new();
    let mut record_ids = Vec::new();
    let mut batch_ids = Vec::new();
    for item in candidates {
        match item.source.as_str() {
            "lineup" => {
                let id = item
                    .content
                    .parse::<Uuid>()
                    .map_err(|_| invalid("invalid lineup identity"))?;
                lineage.insert(item.occurrence, id);
                record_ids.push(id);
            }
            "lineup_batch" => batch_ids.push(item.occurrence),
            "maa" => (),
            _ => return Err(invalid("execution definition provider unavailable")),
        }
    }
    let singles = if record_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, Uuid, String)>(
            "SELECT id,blob_id,catalog_version FROM lineup_recognitions WHERE id=ANY($1)",
        )
        .bind(&record_ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(id, blob, catalog)| (id, (blob, catalog)))
        .collect()
    };
    let mut batches: HashMap<_, _> = if batch_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, Uuid, String, Value, String)>(
            "SELECT r.occurrence_id,r.blob_id,r.catalog_version,b.options,b.model_version
             FROM lineup_recognitions r JOIN lineup_batches b ON b.task_id=r.task_id
             WHERE r.occurrence_id=ANY($1)",
        )
        .bind(&batch_ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(id, blob, catalog, options, model)| (id, (blob, catalog, options, model)))
        .collect()
    };
    let mut unique_maa: HashMap<String, Arc<Definition>> = HashMap::new();
    let mut definitions = HashMap::new();
    for item in candidates {
        let definition = match item.source.as_str() {
            "lineup" => {
                let (blob, catalog) = singles
                    .get(&lineage[&item.occurrence])
                    .ok_or_else(|| invalid("lineup record unavailable"))?;
                Arc::new(lineup(
                    *blob,
                    catalog,
                    LINEUP_MODEL,
                    options(&item.parameters)?,
                )?)
            }
            "lineup_batch" => {
                let (blob, catalog, options, model) = batches
                    .remove(&item.occurrence)
                    .ok_or_else(|| invalid("lineup batch record unavailable"))?;
                Arc::new(lineup(blob, &catalog, &model, options)?)
            }
            "maa" => {
                if let Some(definition) = unique_maa.get(&item.content) {
                    definition.clone()
                } else {
                    let definition = Arc::new(maa::resolve(pool, &item.content).await?);
                    unique_maa.insert(item.content.clone(), definition.clone());
                    definition
                }
            }
            _ => return Err(invalid("execution definition provider unavailable")),
        };
        definitions.insert(item.occurrence, definition);
    }
    Ok(definitions)
}

fn options(parameters: &Map<String, Value>) -> Result<Value, sqlx::Error> {
    let layout = parameters
        .get("layout_hint")
        .map_or(Some("auto"), Value::as_str);
    let mode = parameters
        .get("recognition_mode")
        .map_or(Some("auto"), Value::as_str);
    if parameters
        .keys()
        .any(|key| key != "layout_hint" && key != "recognition_mode")
        || !matches!(
            layout,
            Some("auto" | "attack" | "defense" | "left_attack" | "right_attack")
        )
        || !matches!(mode, Some("auto" | "portrait" | "text"))
    {
        return Err(invalid("invalid lineup parameters"));
    }
    Ok(json!({"layout_hint":layout,"recognition_mode":mode}))
}

pub(super) async fn check_submission(
    pool: &PgPool,
    source: &str,
    content: &str,
    parameters: &Map<String, Value>,
    device: Option<Uuid>,
) -> Result<(), WorkError> {
    match source {
        "lineup" => {
            let options = options(parameters).map_err(|_| {
                WorkError::Invalid("lineup_parameters_invalid", "阵容方向或识别方式无效")
            })?;
            let id = content
                .parse::<Uuid>()
                .map_err(|_| WorkError::Invalid("lineup_id_invalid", "识别记录 ID 无效"))?;
            let (blob, catalog) = sqlx::query_as::<_, (Uuid, String)>(
                "SELECT blob_id,catalog_version FROM lineup_recognitions WHERE id=$1",
            )
            .bind(id)
            .fetch_optional(pool)
            .await?
            .ok_or(WorkError::Missing("lineup_not_found", "Lineup not found"))?;
            lineup(blob, &catalog, LINEUP_MODEL, options)?;
            if device.is_some() {
                return Err(WorkError::Invalid(
                    "lineup_phone_forbidden",
                    "阵容识别仅指定 Linux 终端",
                ));
            }
        }
        "lineup_batch" => {
            return Err(WorkError::Invalid(
                "lineup_batch_endpoint_required",
                "请通过阵容上传入口创建批任务",
            ));
        }
        "maa" => {
            let definition = maa::resolve(pool, content)
                .await
                .map_err(|error| match error {
                    sqlx::Error::Protocol(message) => match message.as_str() {
                        "invalid Maa identity" => WorkError::Invalid(
                            "invalid_maa_content_identity",
                            "Maa content identity must be script:<uuid> or strategy:<uuid>",
                        ),
                        "invalid Maa content UUID" => WorkError::Invalid(
                            "invalid_maa_content_identity",
                            "Maa content identity contains an invalid UUID",
                        ),
                        "published Maa script is unavailable" => WorkError::Missing(
                            "maa_published_script_not_found",
                            "Maa Published Script not found",
                        ),
                        "published Maa strategy is unavailable" => WorkError::Missing(
                            "maa_published_strategy_not_found",
                            "Maa Published Strategy not found",
                        ),
                        _ => WorkError::Conflict(
                            "execution_definition_unavailable",
                            "Published Maa definition is unavailable",
                        ),
                    },
                    other => other.into(),
                })?;
            let device = device.ok_or(WorkError::Invalid(
                "maa_target_device_required",
                "Maa tasks require a phone",
            ))?;
            let mut tx = pool.begin().await?;
            let available = sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM target_devices WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
            )
            .bind(device)
            .fetch_optional(&mut *tx)
            .await?;
            if available.is_none() {
                return Err(WorkError::Missing(
                    "target_device_not_found",
                    "Target Device not found",
                ));
            }
            authorize(&mut tx, content, definition.application, Some(device))
                .await
                .map_err(|error| match error {
                    sqlx::Error::Protocol(_) => WorkError::Conflict(
                        "maa_device_not_applicable",
                        "This category is not authorized for the phone",
                    ),
                    other => other.into(),
                })?;
            tx.commit().await?;
        }
        _ => {
            return Err(WorkError::Invalid(
                "execution_definition_provider_unavailable",
                "Execution definition provider is not registered",
            ));
        }
    }
    Ok(())
}

fn lineup(
    blob_id: Uuid,
    catalog: &str,
    model: &str,
    options: Value,
) -> Result<Definition, sqlx::Error> {
    let mut manifest = json!({"schema_version":1,"executor":LINEUP,"image_resource":"input.png",
                             "catalog_version":catalog,"model_version":model});
    let Value::Object(options) = options else {
        return Err(invalid("invalid lineup batch options"));
    };
    let fields = manifest.as_object_mut().expect("lineup execution manifest");
    for (key, value) in options {
        if fields.insert(key, value).is_some() {
            return Err(invalid("lineup options override fixed fields"));
        }
    }
    Definition::new(
        format!("{model}:{catalog}"),
        manifest,
        CapabilityRequirements {
            provider_keys: vec![LINEUP.to_owned()],
            min_memory_bytes: 1 << 30,
            min_storage_bytes: 64 << 20,
            ..CapabilityRequirements::default()
        },
        vec![ResourceRef {
            blob_id,
            key: "input.png".to_owned(),
            role: "lineup_input".to_owned(),
        }],
        None,
    )
}

pub(super) async fn authorize(
    tx: &mut Transaction<'_, Postgres>,
    content: &str,
    application: Option<Uuid>,
    device: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let Some(application) = application else {
        if device.is_some() {
            return Err(invalid("lineup tasks cannot target a phone"));
        }
        return Ok(());
    };
    let device = device.ok_or_else(|| invalid("Maa tasks require a phone"))?;
    let (kind, id) = maa::identity(content)?;
    let statement = match kind {
        "script" => {
            "SELECT application_id FROM maa_scripts WHERE id=$1 AND deleted_at IS NULL AND script_type<>'standard'"
        }
        _ => "SELECT application_id FROM maa_strategies WHERE id=$1 AND deleted_at IS NULL",
    };
    let active = sqlx::query_scalar::<_, Uuid>(statement)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    if active != Some(application) {
        return Err(invalid("Maa content application changed"));
    }
    let authorized = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM maa_applications a JOIN maa_application_devices d
           ON d.application_id=a.id AND d.package_name=a.package_name
         WHERE a.id=$1 AND a.deleted_at IS NULL AND d.device_id=$2 AND d.deleted_at IS NULL)",
    )
    .bind(application)
    .bind(device)
    .fetch_one(&mut **tx)
    .await?;
    if !authorized {
        return Err(invalid("Maa category is not authorized for the phone"));
    }
    Ok(())
}

pub(crate) async fn lock_task_content(
    tx: &mut Transaction<'_, Postgres>,
    source: &str,
    content: &str,
) -> Result<(), WorkError> {
    if source != "maa" {
        return Ok(());
    }
    const CHANGED: WorkError =
        WorkError::Conflict("task_content_changed", "任务内容已失效, 请刷新后重新选择");
    let (kind, id) = maa::identity(content).map_err(|_| CHANGED)?;
    let query = match kind {
        "script" => "SELECT id FROM maa_scripts WHERE id=$1 AND deleted_at IS NULL FOR SHARE",
        _ => "SELECT id FROM maa_strategies WHERE id=$1 AND deleted_at IS NULL FOR SHARE",
    };
    sqlx::query_scalar::<_, Uuid>(query)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(CHANGED)?;
    Ok(())
}

pub(super) fn invalid(message: &'static str) -> sqlx::Error {
    sqlx::Error::Protocol(message.to_owned())
}
