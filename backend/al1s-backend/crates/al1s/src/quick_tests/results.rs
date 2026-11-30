use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    CONFLICT, EXPIRED, Error, MISSING, RECEIPT_MISSING, Session, Store, expire, get, validate_key,
};

const FINISHED: Error = Error::maa(
    409,
    "quick_test_session_conflict",
    "Quick-test session was already completed by a different result",
);

#[derive(Deserialize)]
pub(crate) struct ResultInput {
    session_id: Uuid,
    candidate_version_id: Uuid,
    candidate_manifest_hash: String,
    definition_hash: String,
    executor_version: String,
    passed: bool,
    error_code: Option<String>,
    #[serde(default)]
    diagnostic: Map<String, Value>,
}

impl ResultInput {
    pub(crate) fn shape_valid(&self) -> bool {
        let is_hash = |value: &str| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        is_hash(&self.candidate_manifest_hash)
            && is_hash(&self.definition_hash)
            && (1..=100).contains(&self.executor_version.chars().count())
            && self
                .error_code
                .as_ref()
                .is_none_or(|value| value.chars().count() <= 100)
    }
    fn status(&self) -> &'static str {
        if self.passed { "passed" } else { "failed" }
    }
    fn check_identity(&self, session: &Session, terminal: Uuid) -> Result<(), Error> {
        if session.terminal != terminal {
            return Err(Error::maa(
                403,
                "quick_test_terminal_mismatch",
                "Quick-test result came from a different terminal",
            ));
        }
        if session.version != self.candidate_version_id
            || session.manifest_hash != self.candidate_manifest_hash
            || session.definition_hash != self.definition_hash
        {
            return Err(Error::maa(
                409,
                "quick_test_identity_mismatch",
                "Quick-test result does not match the issued immutable definition",
            ));
        }
        Ok(())
    }
}

impl Store {
    pub(crate) async fn result(
        &self,
        script: Uuid,
        terminal: Uuid,
        input: ResultInput,
        key: &str,
        correlation: Uuid,
    ) -> Result<Value, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let session = get(&mut tx, input.session_id, true).await?;
        if session.script != script {
            return Err(MISSING);
        }
        input.check_identity(&session, terminal)?;
        if session.status == "expired" || session.expires <= now {
            if matches!(session.status.as_str(), "issued" | "claimed") {
                expire(&mut tx, &session, now).await?;
                tx.commit().await?;
            }
            return Err(EXPIRED);
        }
        if session.status == "completed" {
            let receipt = session.receipt.ok_or(RECEIPT_MISSING)?;
            let (status, executor, stored_key, error) =
                sqlx::query_as::<_, (String, String, String, Option<String>)>(
                    "SELECT status,executor_version,idempotency_key,error_code
                 FROM maa_script_qualification_receipts WHERE id=$1",
                )
                .bind(receipt)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(RECEIPT_MISSING)?;
            if status != input.status()
                || executor != input.executor_version
                || stored_key != key
                || error != input.error_code
            {
                return Err(FINISHED);
            }
            return Ok(completed(
                session.id,
                receipt,
                &status,
                session.completed.ok_or(RECEIPT_MISSING)?,
            ));
        }
        if session.status != "claimed" {
            return Err(Error::maa(
                409,
                "quick_test_claim_required",
                "Quick-test session must be claimed before a result is submitted",
            ));
        }
        validate_key(key, 400)?;
        if input.executor_version.trim().is_empty() {
            return Err(Error::maa(
                400,
                "invalid_executor_version",
                "Executor version must contain 1 to 100 characters",
            ));
        }
        if input.passed && input.error_code.is_some() {
            return Err(Error::maa(
                400,
                "invalid_quick_test_result",
                "A passed quick test cannot contain an error code",
            ));
        }
        if !input.passed && input.error_code.as_ref().is_none_or(String::is_empty) {
            return Err(Error::maa(
                400,
                "invalid_quick_test_result",
                "A failed quick test must contain an error code of at most 100 characters",
            ));
        }
        let version = lock_candidate(&mut tx, script, session.version).await?;
        if version != session.manifest_hash {
            return Err(Error::maa(
                409,
                "quick_test_hash_mismatch",
                "Quick test result does not match the candidate content hash",
            ));
        }
        let kind = if session.selected().is_some() {
            "step_test"
        } else {
            "quick_test"
        };
        let status = input.status();
        let existing=sqlx::query_as::<_,(Uuid,String,Option<Uuid>,Option<Uuid>,String,String,Option<String>)>(
            "SELECT id,status,terminal_id,target_device_id,manifest_hash,executor_version,error_code
             FROM maa_script_qualification_receipts WHERE script_version_id=$1 AND kind=$2 AND idempotency_key=$3",
        ).bind(session.version).bind(kind).bind(key).fetch_optional(&mut *tx).await?;
        let receipt = if let Some((receipt, prior, owner, target, hash, executor, error)) = existing
        {
            if prior != status
                || owner != Some(terminal)
                || target != Some(session.target)
                || hash != version
                || executor != input.executor_version
                || error != input.error_code
            {
                return Err(Error::maa(
                    409,
                    "quick_test_idempotency_conflict",
                    "Quick test result key was already used for different content",
                ));
            }
            let in_use=sqlx::query_scalar::<_,bool>(
                "SELECT EXISTS(SELECT 1 FROM maa_quick_test_sessions WHERE qualification_receipt_id=$1 AND id<>$2)",
            ).bind(receipt).bind(session.id).fetch_one(&mut *tx).await?;
            if in_use {
                return Err(CONFLICT);
            }
            receipt
        } else {
            let qualification = Qualification {
                script,
                version: session.version,
                manifest_hash: &version,
                kind,
                status,
                key,
                terminal: Some(terminal),
                target: Some(session.target),
                executor: &input.executor_version,
                error: input.error_code.as_deref(),
                diagnostic: Value::Object(input.diagnostic),
            };
            insert_qualification(&mut tx, qualification, correlation, now).await?
        };
        let completed_at=sqlx::query_scalar::<_,DateTime<Utc>>(
            "UPDATE maa_quick_test_sessions SET status='completed',completed_at=$3,qualification_receipt_id=$4,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND status='claimed' RETURNING completed_at",
        ).bind(session.id).bind(session.row_version).bind(now).bind(receipt)
            .fetch_optional(&mut *tx).await?.ok_or(CONFLICT)?;
        tx.commit().await?;
        Ok(completed(session.id, receipt, status, completed_at))
    }
}

fn completed(session: Uuid, receipt: Uuid, status: &str, now: DateTime<Utc>) -> Value {
    json!({"session_id":session,"session_status":"completed","receipt_id":receipt,
           "qualification_status":status,"completed_at":now})
}

pub(super) async fn lock_candidate(
    tx: &mut Transaction<'_, Postgres>,
    script: Uuid,
    version: Uuid,
) -> Result<String, Error> {
    let (pending,published)=sqlx::query_as::<_,(Option<Uuid>,Option<Uuid>)>(
        "SELECT candidate_version_id,current_version_id FROM maa_scripts WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
    ).bind(script).fetch_optional(&mut **tx).await?.ok_or(Error::maa(404,"script_not_found","Script was not found"))?;
    if pending != Some(version) && published != Some(version) {
        return Err(Error::maa(
            409,
            "candidate_version_changed",
            "Requested version is no longer the script candidate",
        ));
    }
    sqlx::query_scalar("SELECT manifest_hash FROM maa_script_versions WHERE id=$1 AND script_id=$2")
        .bind(version)
        .bind(script)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::maa(
            409,
            "candidate_version_missing",
            "Script candidate version was not found",
        ))
}

pub(crate) struct Qualification<'a> {
    pub script: Uuid,
    pub version: Uuid,
    pub manifest_hash: &'a str,
    pub kind: &'a str,
    pub status: &'a str,
    pub key: &'a str,
    pub terminal: Option<Uuid>,
    pub target: Option<Uuid>,
    pub executor: &'a str,
    pub error: Option<&'a str>,
    pub diagnostic: Value,
}

pub(crate) async fn save_qualification(
    tx: &mut Transaction<'_, Postgres>,
    record: &Qualification<'_>,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar::<_,Uuid>(
        "INSERT INTO maa_script_qualification_receipts (id,script_version_id,manifest_hash,kind,status,
          idempotency_key,terminal_id,target_device_id,executor_version,error_code,diagnostic,correlation_id,created_at)
         VALUES (gen_random_uuid(),$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) RETURNING id",
    ).bind(record.version).bind(record.manifest_hash).bind(record.kind).bind(record.status).bind(record.key)
        .bind(record.terminal).bind(record.target).bind(record.executor).bind(record.error)
        .bind(&record.diagnostic).bind(correlation).bind(now).fetch_one(&mut **tx).await
}

pub(super) async fn insert_qualification(
    tx: &mut Transaction<'_, Postgres>,
    record: Qualification<'_>,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    let id = save_qualification(tx, &record, correlation, now).await?;
    sqlx::query(
        "WITH event AS (
            INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,correlation_id,
                occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
            VALUES (gen_random_uuid(),'maa.script.validation-state-changed.v1',1,'maa_script',$1,$2,$3,$4,'pending',0,$3,1,'maa')
         )
         INSERT INTO audit_logs (id,actor_type,actor_id,action,target_type,target_id,correlation_id,details,summary,owner_module)
         VALUES (gen_random_uuid(),CASE WHEN $5::uuid IS NULL THEN 'operator' ELSE 'terminal' END,$5,$6,
            'maa_script',$1,$2,$7,'Maa script qualification recorded','maa')",
    ).bind(record.script).bind(correlation).bind(now)
        .bind(json!({"script_id":record.script,"script_version_id":record.version,"manifest_hash":record.manifest_hash,
            "qualification":record.kind,"status":record.status})).bind(record.terminal)
        .bind(format!("maa.script.{}",record.kind)).bind(json!({"receipt_id":id,"script_version_id":record.version,
            "manifest_hash":record.manifest_hash,"status":record.status,"error_code":record.error}))
        .execute(&mut **tx).await?;
    Ok(id)
}
