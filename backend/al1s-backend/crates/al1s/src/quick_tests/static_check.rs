use std::collections::HashMap;

use al1s_maa::{ValidationIssue, validate_script_document};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    Error, Store, VALIDATOR_VERSION,
    results::{Qualification, insert_qualification, lock_candidate},
    validate_key,
};
use crate::scheduler::candidate_recovery;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_static_contract.rs"]
mod tests;

#[derive(Deserialize)]
pub(crate) struct StaticInput {
    pub candidate_version_id: Uuid,
}

impl Store {
    pub(crate) async fn static_check(
        &self,
        script: Uuid,
        input: StaticInput,
        key: &str,
        correlation: Uuid,
    ) -> Result<Value, Error> {
        validate_key(key, 400)?;
        let version = input.candidate_version_id;
        let mut tx = self.pool.begin().await?;
        let hash = lock_candidate(&mut tx, script, version).await?;
        let existing=sqlx::query_as::<_,(Uuid,String,String,DateTime<Utc>,Value)>(
            "SELECT id,status,executor_version,created_at,diagnostic FROM maa_script_qualification_receipts
             WHERE script_version_id=$1 AND kind='static_check' AND idempotency_key=$2",
        ).bind(version).bind(key).fetch_optional(&mut *tx).await?;
        if let Some((id, status, executor, created, diagnostic)) = existing {
            tx.commit().await?;
            return Ok(response(
                id,
                &status,
                &executor,
                created,
                diagnostic.get("issues").cloned().unwrap_or(json!([])),
            ));
        }
        let (application, kind, state, name) = sqlx::query_as::<_, (Uuid, String, String, String)>(
            "SELECT application_id,script_type,status,name FROM maa_scripts WHERE id=$1",
        )
        .bind(script)
        .fetch_one(&mut *tx)
        .await?;
        let package = sqlx::query_scalar::<_, String>(
            "SELECT package_name FROM maa_applications WHERE id=$1 AND deleted_at IS NULL",
        )
        .bind(application)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::maa(
            404,
            "application_not_found",
            "Application was not found",
        ))?;
        let manifest =
            sqlx::query_scalar::<_, Value>("SELECT manifest FROM maa_script_versions WHERE id=$1")
                .bind(version)
                .fetch_one(&mut *tx)
                .await?;
        let mut issues = validate_manifest(&manifest, &kind, &package);
        if issues.is_empty() {
            issues = resource_issues(&mut tx, &manifest, Some(version)).await?;
        }
        if issues.is_empty() {
            issues.extend(
                candidate_recovery(
                    &mut tx,
                    (
                        script,
                        application,
                        kind,
                        state,
                        name,
                        version,
                        manifest,
                        hash.clone(),
                    ),
                )
                .await?,
            );
        }
        let first = issues.first().map(|issue| issue.code);
        let status = if first.is_none() { "passed" } else { "failed" };
        let issues = json!(issues);
        let id = insert_qualification(
            &mut tx,
            Qualification {
                script,
                version,
                manifest_hash: &hash,
                kind: "static_check",
                status,
                key,
                terminal: None,
                target: None,
                executor: VALIDATOR_VERSION,
                error: first,
                diagnostic: json!({"issues":issues,"validator_version":VALIDATOR_VERSION}),
            },
            correlation,
            Utc::now(),
        )
        .await?;
        let created = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT created_at FROM maa_script_qualification_receipts WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(response(id, status, VALIDATOR_VERSION, created, issues))
    }
}

fn response(
    id: Uuid,
    status: &str,
    executor: &str,
    created: DateTime<Utc>,
    issues: Value,
) -> Value {
    json!({"receipt_id":id,"kind":"static_check","status":status,"executor_version":executor,
           "created_at":created,"issues":issues})
}

pub(crate) fn validate_manifest(
    manifest: &Value,
    kind: &str,
    package: &str,
) -> Vec<ValidationIssue> {
    let validation = validate_script_document(manifest, false);
    let mut issues = validation.issues;
    if validation
        .script_type
        .is_some_and(|declared| declared != kind)
    {
        issues.push(ValidationIssue {
            code: "script_type_mismatch",
            message: "Candidate script type differs from its script record",
            pointer: "/script_type".to_owned(),
        });
    }
    let target = &manifest["target"];
    if target.is_object() && target["application_package"] != package {
        issues.push(ValidationIssue {
            code: "script_application_mismatch",
            message: "Candidate target differs from its application category",
            pointer: "/target/application_package".to_owned(),
        });
    }
    issues
}

struct Resource<'a> {
    id: Uuid,
    hash: &'a str,
    media: &'a str,
    size: u64,
    pointer: String,
    role: String,
}

fn declared<'a>(
    value: &'a Value,
    pointer: String,
    found: &mut Vec<Resource<'a>>,
) -> Result<(), ValidationIssue> {
    match value {
        Value::Object(object) => {
            if object.contains_key("$blob") {
                let invalid = || ValidationIssue {
                    code: "invalid_blob_reference",
                    message: "Blob reference fields are invalid",
                    pointer: pointer.clone(),
                };
                let id = value["$blob"]
                    .as_str()
                    .and_then(|id| id.parse().ok())
                    .ok_or_else(invalid)?;
                let hash = value["sha256"].as_str().ok_or_else(invalid)?;
                let media = value["media_type"].as_str().ok_or_else(invalid)?;
                let size = value["size_bytes"].as_u64().ok_or_else(invalid)?;
                let tail = pointer
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .replace("~1", "/")
                    .replace("~0", "~");
                let role = tail.strip_suffix("_base64").unwrap_or(&tail);
                let role = if role.is_empty() { "resource" } else { role }
                    .chars()
                    .take(64)
                    .collect();
                found.push(Resource {
                    id,
                    hash,
                    media,
                    size,
                    pointer,
                    role,
                });
            } else {
                for (key, node) in object {
                    declared(
                        node,
                        format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1")),
                        found,
                    )?;
                }
            }
        }
        Value::Array(array) => {
            for (index, node) in array.iter().enumerate() {
                declared(node, format!("{pointer}/{index}"), found)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn version_links(manifest: &Value) -> Result<Value, ValidationIssue> {
    let mut resources = Vec::new();
    declared(manifest, String::new(), &mut resources)?;
    Ok(json!(
        resources
            .into_iter()
            .map(|r| json!({
                "blob_id":r.id,"json_pointer":r.pointer,"resource_role":r.role
            }))
            .collect::<Vec<_>>()
    ))
}

pub(crate) async fn resource_issues(
    tx: &mut Transaction<'_, Postgres>,
    manifest: &Value,
    version: Option<Uuid>,
) -> Result<Vec<ValidationIssue>, sqlx::Error> {
    let mut resources = Vec::new();
    if let Err(issue) = declared(manifest, String::new(), &mut resources) {
        return Ok(vec![issue]);
    }
    let mut matches = HashMap::new();
    if !resources.is_empty() {
        let hashes = resources.iter().map(|value| value.hash).collect::<Vec<_>>();
        let rows=sqlx::query_as::<_,(String,Uuid,i64,String)>(
            "SELECT sha256,id,size_bytes,media_type FROM blob_objects WHERE sha256=ANY($1) AND status='ready'",
        ).bind(&hashes).fetch_all(&mut **tx).await?;
        matches.extend(
            rows.into_iter()
                .map(|(hash, id, size, media)| (hash, (id, size, media))),
        );
    }
    let mut issues = Vec::new();
    for item in &resources {
        let (code, message) = match matches.get(item.hash) {
            None => (
                "required_resource_missing",
                "Candidate resource is not ready",
            ),
            Some((id, size, media))
                if *id != item.id
                    || u64::try_from(*size).ok() != Some(item.size)
                    || media.to_lowercase() != item.media.to_lowercase() =>
            {
                (
                    "resource_metadata_mismatch",
                    "Candidate resource metadata differs from the Blob catalog",
                )
            }
            _ => continue,
        };
        issues.push(ValidationIssue {
            code,
            message,
            pointer: item.pointer.clone(),
        });
    }
    if let Some(version) = version {
        let stored = sqlx::query_as::<_, (Uuid, String, String, i32)>(
            "SELECT blob_id,json_pointer,resource_role,ordinal FROM maa_script_version_blobs
              WHERE script_version_id=$1 ORDER BY ordinal,json_pointer",
        )
        .bind(version)
        .fetch_all(&mut **tx)
        .await?;
        if stored.len() != resources.len()
            || stored.iter().zip(resources).enumerate().any(
                |(index, ((id, pointer, role, ordinal), expected))| {
                    *id != expected.id
                        || pointer != &expected.pointer
                        || role != &expected.role
                        || *ordinal != index as i32
                },
            )
        {
            issues.push(ValidationIssue {
                code: "resource_reference_mismatch",
                message: "Candidate resource references differ from its immutable manifest",
                pointer: "/".to_owned(),
            });
        }
    }
    Ok(issues)
}
