use al1s_maa::ValidationIssue;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    Error, Mutation, SCRIPT_FIELDS, STALE, Script, Store, application,
    mutations::{Reservation, record},
    script_row,
};
use crate::quick_tests::{
    Qualification, VALIDATOR_VERSION, resource_issues, save_qualification, validate_manifest,
    version_links,
};
use crate::scheduler::candidate_recovery;

#[derive(Deserialize)]
pub(crate) struct DocumentInput {
    manifest: Map<String, Value>,
    device_id: Uuid,
}

impl Store {
    pub(crate) async fn save_document(
        &self,
        id: Uuid,
        expected: i64,
        input: DocumentInput,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        let manifest = Value::Object(input.manifest);
        let mut write=match Reservation::acquire(&self.pool,format!("maa.scripts.document.save:{id}"),key,
            &json!({"manifest":manifest,"device_id":input.device_id,"expected_row_version":expected})).await?{
            Reservation::Replay(receipt)=>return Ok(receipt),
            Reservation::Write(write)=>write,
        };
        if manifest["steps"].as_array().is_none_or(Vec::is_empty) {
            return Err(Error::maa(
                422,
                "empty_script",
                "保存前至少添加一个完整步骤",
            ));
        }
        let owner = script_row(&mut write.tx, id, false).await?.application;
        let package = application(&mut write.tx, owner, true).await?;
        let initial = script_row(&mut write.tx, id, true).await?;
        if initial.application != owner {
            return Err(STALE);
        }
        if initial.kind == "standard" {
            return Err(Error::maa(
                409,
                "legacy_script_type",
                "普通脚本不能在新编辑器保存",
            ));
        }
        if initial.candidate.is_some() {
            return Err(Error::maa(
                409,
                "legacy_candidate_requires_migration",
                "旧候选版本尚未迁移。不能用新编辑器直接覆盖",
            ));
        }
        let bound=sqlx::query_scalar::<_,bool>(
            "SELECT EXISTS(SELECT 1 FROM maa_application_devices WHERE device_id=$1 AND package_name=$2
                AND application_id=$3 AND deleted_at IS NULL)",
        ).bind(input.device_id).bind(&package).bind(owner).fetch_one(&mut *write.tx).await?;
        if !bound {
            return Err(Error::maa(
                403,
                "script_device_not_applicable",
                "该脚本分类未授权给当前手机",
            ));
        }
        let saved = publish_document(
            &mut write.tx,
            &initial,
            &package,
            expected,
            manifest,
            (correlation, Utc::now(), "document_save"),
        )
        .await?;
        write
            .commit(
                "maa_script",
                id,
                200,
                json!({"script":saved.receipt_view()}),
            )
            .await
    }
}

pub(super) async fn publish_document(
    tx: &mut Transaction<'_, Postgres>,
    initial: &Script,
    package: &str,
    expected: i64,
    manifest: Value,
    (correlation, now, source): (Uuid, DateTime<Utc>, &str),
) -> Result<Script, Error> {
    let id = initial.id;
    let owner = initial.application;
    if i64::from(initial.row_version) != expected {
        return Err(Error::detailed(
            409,
            "stale_script",
            "Script changed concurrently",
            json!({"expected_version":expected}),
        ));
    }
    let hash = al1s_maa::manifest_hash(&manifest);
    let new_version = Uuid::new_v4();
    let mut issues = validate_manifest(&manifest, &initial.kind, package);
    if issues.is_empty() {
        issues = resource_issues(tx, &manifest, None).await?;
    }
    if issues.is_empty() {
        issues.extend(
            candidate_recovery(
                tx,
                (
                    id,
                    owner,
                    initial.kind.clone(),
                    initial.status.clone(),
                    initial.name.clone(),
                    new_version,
                    manifest.clone(),
                    hash.clone(),
                ),
            )
            .await?,
        );
    }
    if !issues.is_empty() {
        return Err(validation_failure(&issues));
    }
    let existing=sqlx::query_scalar::<_,Uuid>(
            "SELECT id FROM maa_script_versions WHERE script_id=$1 AND manifest_hash=$2 ORDER BY revision DESC LIMIT 1",
        ).bind(id).bind(&hash).fetch_optional(&mut **tx).await?;
    let version = if let Some(id) = existing {
        id
    } else {
        insert_version(tx, id, new_version, &hash, &manifest, now).await?;
        new_version
    };
    ensure_static_pass(tx, id, version, &hash, (correlation, now, source)).await?;
    let query=format!(
            "UPDATE maa_scripts s SET current_version_id=$3,candidate_version_id=NULL,status='active',
                updated_at=$4,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL AND status<>'retired' AND candidate_version_id IS NULL
             RETURNING {SCRIPT_FIELDS}",
        );
    let row = sqlx::query(&query)
        .bind(id)
        .bind(expected)
        .bind(version)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(reference_change)?
        .ok_or(STALE)?;
    let saved = Script::from_row(&row)?;
    let details = json!({"previous_version_id":initial.current,"published_version_id":version,
            "manifest_hash":hash,"row_version":saved.row_version});
    let payload = json!({"script_id":id,"previous_version_id":initial.current,"published_version_id":version,
            "manifest_hash":hash,"row_version":saved.row_version});
    record(
        tx,
        ("maa_script", id),
        (
            "maa.script.publish",
            "Maa script version published",
            "maa.script.version-published.v1",
        ),
        correlation,
        now,
        details,
        payload,
    )
    .await?;
    Ok(saved)
}

async fn insert_version(
    tx: &mut Transaction<'_, Postgres>,
    script: Uuid,
    id: Uuid,
    hash: &str,
    manifest: &Value,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let links = version_links(manifest).map_err(|issue| validation_failure(&[issue]))?;
    sqlx::query(
        "INSERT INTO maa_script_versions (id,script_id,revision,schema_version,manifest_hash,manifest,created_at)
         SELECT $1,$2,coalesce(max(revision),0)+1,2,$3,$4,$5 FROM maa_script_versions WHERE script_id=$2",
    ).bind(id).bind(script).bind(hash).bind(manifest).bind(now).execute(&mut **tx).await.map_err(reference_change)?;
    sqlx::query(
        "INSERT INTO maa_script_version_blobs (script_version_id,blob_id,json_pointer,resource_role,ordinal)
         SELECT $1,(r.value->>'blob_id')::uuid,r.value->>'json_pointer',r.value->>'resource_role',(r.ordinality-1)::int
         FROM jsonb_array_elements($2) WITH ORDINALITY r(value,ordinality)",
    ).bind(id).bind(links).execute(&mut **tx).await?;
    Ok(())
}

async fn ensure_static_pass(
    tx: &mut Transaction<'_, Postgres>,
    script: Uuid,
    version: Uuid,
    hash: &str,
    (correlation, now, source): (Uuid, DateTime<Utc>, &str),
) -> Result<(), Error> {
    let key = format!("static:{VALIDATOR_VERSION}:{hash}");
    let existing = sqlx::query_scalar::<_, String>(
        "SELECT status FROM maa_script_qualification_receipts
         WHERE script_version_id=$1 AND kind='static_check' AND idempotency_key=$2",
    )
    .bind(version)
    .bind(&key)
    .fetch_optional(&mut **tx)
    .await?;
    match existing.as_deref() {
        Some("passed") => return Ok(()),
        Some(_) => {
            return Err(Error::maa(
                409,
                "static_check_receipt_conflict",
                "The same validator previously rejected this immutable version",
            ));
        }
        None => {}
    }
    save_qualification(
        tx,
        &Qualification {
            script,
            version,
            manifest_hash: hash,
            kind: "static_check",
            status: "passed",
            key: &key,
            terminal: None,
            target: None,
            executor: VALIDATOR_VERSION,
            error: None,
            diagnostic: json!({"issue_count":0,"source":source}),
        },
        correlation,
        now,
    )
    .await?;
    Ok(())
}

fn validation_failure(issues: &[ValidationIssue]) -> Error {
    let first = &issues[0];
    Error::detailed(
        422,
        first.code,
        format!("Candidate failed static validation at {}", first.pointer),
        json!({"pointer":first.pointer,"issues":issues}),
    )
}

pub(super) fn reference_change(error: sqlx::Error) -> Error {
    if error
        .as_database_error()
        .and_then(|error| error.constraint())
        == Some("ck_maa_reference_active")
    {
        Error::maa(
            409,
            "script_reference_changed",
            "引用脚本已被删除。请刷新并重新选择。",
        )
    } else {
        error.into()
    }
}
