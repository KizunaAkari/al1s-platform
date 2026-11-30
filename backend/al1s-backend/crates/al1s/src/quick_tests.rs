use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use crate::scheduler::{control::admit_work, quick_candidate};

mod events;
mod results;
mod static_check;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/maa_quick_test.rs"]
mod tests;
pub(crate) use events::EventInput;
pub(crate) use results::ResultInput;
pub(crate) use results::{Qualification, save_qualification};
pub(crate) use static_check::StaticInput;
pub(crate) use static_check::{resource_issues, validate_manifest, version_links};

pub(crate) const VALIDATOR_VERSION: &str = "maa-dsl-v2.2";
const FIELDS:&str="id,script_id,script_version_id,manifest_hash,definition_hash,definition,terminal_id,
    target_device_id,status,expires_at,started_at,cancel_requested_at,completed_at,qualification_receipt_id,
    created_at,row_version,event_last_sequence";

const MISSING: Error = Error::maa(
    404,
    "quick_test_session_not_found",
    "Quick-test session was not found",
);
const RECEIPT_MISSING: Error = Error::maa(
    409,
    "quick_test_receipt_missing",
    "Completed quick-test receipt is unavailable",
);
const CONFLICT: Error = Error::maa(
    409,
    "quick_test_session_conflict",
    "Quick-test session changed concurrently",
);
const EXPIRED: Error = Error::maa(
    409,
    "quick_test_session_expired",
    "Quick-test session has expired",
);
const IDEMPOTENCY: Error = Error::maa(
    409,
    "quick_test_idempotency_conflict",
    "Idempotency key was already used for a different quick test",
);
const BAD_DEFINITION: Error = Error::maa(
    500,
    "quick_test_definition_invalid",
    "Quick-test definition is incomplete",
);

#[derive(Debug)]
pub(crate) enum Error {
    Domain {
        status: u16,
        code: &'static str,
        message: &'static str,
        context: bool,
    },
    Detailed {
        status: u16,
        code: &'static str,
        message: String,
        context: Value,
    },
    Database(sqlx::Error),
}

impl Error {
    pub(crate) fn detailed(
        status: u16,
        code: &'static str,
        message: impl Into<String>,
        context: Value,
    ) -> Self {
        Self::Detailed {
            status,
            code,
            message: message.into(),
            context,
        }
    }
    pub(crate) const fn maa(status: u16, code: &'static str, message: &'static str) -> Self {
        Self::Domain {
            status,
            code,
            message,
            context: true,
        }
    }
    pub(crate) const fn execution(status: u16, code: &'static str, message: &'static str) -> Self {
        Self::Domain {
            status,
            code,
            message,
            context: false,
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    pool: PgPool,
}

struct Session {
    id: Uuid,
    script: Uuid,
    version: Uuid,
    manifest_hash: String,
    definition_hash: String,
    definition: Value,
    terminal: Uuid,
    target: Uuid,
    status: String,
    expires: DateTime<Utc>,
    started: Option<DateTime<Utc>>,
    cancel: Option<DateTime<Utc>>,
    completed: Option<DateTime<Utc>>,
    receipt: Option<Uuid>,
    created: DateTime<Utc>,
    row_version: i32,
    last_sequence: i32,
}

impl Session {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            script: row.try_get("script_id")?,
            version: row.try_get("script_version_id")?,
            manifest_hash: row.try_get("manifest_hash")?,
            definition_hash: row.try_get("definition_hash")?,
            definition: row.try_get("definition")?,
            terminal: row.try_get("terminal_id")?,
            target: row.try_get("target_device_id")?,
            status: row.try_get("status")?,
            expires: row.try_get("expires_at")?,
            started: row.try_get("started_at")?,
            cancel: row.try_get("cancel_requested_at")?,
            completed: row.try_get("completed_at")?,
            receipt: row.try_get("qualification_receipt_id")?,
            created: row.try_get("created_at")?,
            row_version: row.try_get("row_version")?,
            last_sequence: row.try_get("event_last_sequence")?,
        })
    }
    fn summary(&self) -> Value {
        summary(
            self.id,
            self.script,
            self.version,
            &self.manifest_hash,
            &self.definition_hash,
            self.target,
            &self.status,
            self.expires,
            self.row_version,
        )
    }
    fn selected(&self) -> Option<i32> {
        self.definition["manifest"]["debug_step_number"]
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
    }
    fn issue_response(self) -> Value {
        json!({"session_id":self.id,"status":self.status,"script_id":self.script,
           "candidate_version_id":self.version,"candidate_manifest_hash":self.manifest_hash,
           "terminal_id":self.terminal,"target_device_id":self.target,"expires_at":self.expires,
           "definition":self.definition})
    }
    fn claim_response(mut self) -> Value {
        let summary = self.summary();
        self.definition["canonical_manifest"] =
            json!(al1s_maa::canonical_json(&self.definition["manifest"]));
        json!({"session":summary,"definition":self.definition})
    }
}

fn summary(
    id: Uuid,
    script: Uuid,
    version: Uuid,
    manifest: &str,
    definition: &str,
    target: Uuid,
    status: &str,
    expires: DateTime<Utc>,
    row_version: i32,
) -> Value {
    json!({"session_id":id,"script_id":script,"candidate_version_id":version,
           "candidate_manifest_hash":manifest,"definition_hash":definition,"target_device_id":target,
           "status":status,"expires_at":expires,"row_version":row_version})
}

#[derive(Deserialize)]
pub(crate) struct Issue {
    candidate_version_id: Uuid,
    terminal_id: Uuid,
    target_device_id: Uuid,
    #[serde(default = "default_ttl")]
    pub ttl_seconds: i32,
    pub step_number: Option<i32>,
}
fn default_ttl() -> i32 {
    900
}

impl Store {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn issue(
        &self,
        script: Uuid,
        input: Issue,
        key: &str,
    ) -> Result<Value, Error> {
        let version = input.candidate_version_id;
        let matches_issue = |session: Session| {
            if session.script != script
                || session.terminal != input.terminal_id
                || session.target != input.target_device_id
                || session.selected() != input.step_number
            {
                return Err(IDEMPOTENCY);
            }
            Ok(session.issue_response())
        };
        let mut tx = self.pool.begin().await?;
        require_assignment(&mut tx, &input).await?;
        validate_key(key, 422)?;
        authorize(&mut tx, script, input.target_device_id).await?;
        if !(60..=14_400).contains(&input.ttl_seconds) {
            return Err(Error::maa(
                422,
                "invalid_quick_test_ttl",
                "Quick-test TTL must be between 60 seconds and 4 hours",
            ));
        }
        let replay = by_key(&mut tx, version, key).await?;
        tx.commit().await?;
        if let Some(session) = replay {
            return matches_issue(session);
        }
        let mut definition = quick_candidate(&self.pool, script, version).await?;
        if let Some(step) = input.step_number {
            select_step(&mut definition, step)?;
        }
        let hash = definition["manifest_hash"].as_str().ok_or(BAD_DEFINITION)?;
        let candidate = definition["manifest"]["candidate_manifest_hash"]
            .as_str()
            .ok_or(BAD_DEFINITION)?;
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        if let Some(session) = by_key(&mut tx, version, key).await? {
            tx.commit().await?;
            return matches_issue(session);
        }
        admit_work(
            &mut tx,
            Some(input.terminal_id),
            Some(input.target_device_id),
        )
        .await
        .map_err(|error| match error {
            crate::scheduler::control::Error::Conflict(code, message) => {
                Error::execution(409, code, message)
            }
            crate::scheduler::control::Error::Database(error) => error.into(),
            _ => CONFLICT,
        })?;
        require_assignment(&mut tx, &input).await?;
        authorize(&mut tx, script, input.target_device_id).await?;
        let current_hash = results::lock_candidate(&mut tx, script, version).await?;
        if current_hash != candidate {
            return Err(Error::maa(
                409,
                "quick_test_hash_mismatch",
                "Quick test result does not match the candidate content hash",
            ));
        }
        let issued=sqlx::query_scalar::<_,Uuid>(
            "INSERT INTO maa_quick_test_sessions (id,script_id,script_version_id,manifest_hash,definition_hash,
               definition,terminal_id,target_device_id,status,request_idempotency_key,
               expires_at,created_at,row_version,event_last_sequence)
             VALUES (gen_random_uuid(),$1,$2,$3,$4,$5,$6,$7,'issued',$8,$9,$10,1,0)
             ON CONFLICT (script_version_id,request_idempotency_key) DO NOTHING RETURNING id",
        ).bind(script).bind(version).bind(candidate).bind(hash).bind(&definition).bind(input.terminal_id)
            .bind(input.target_device_id).bind(key).bind(now+TimeDelta::seconds(i64::from(input.ttl_seconds))).bind(now)
            .fetch_optional(&mut *tx).await?;
        let Some(id) = issued else {
            let existing = by_key(&mut tx, version, key).await?.ok_or(CONFLICT)?;
            tx.commit().await?;
            return matches_issue(existing);
        };
        sqlx::query(
            "INSERT INTO maa_quick_test_blobs (session_id,blob_id,resource_key,role,ordinal)
             SELECT $1,(r.value->>'blob_id')::uuid,r.value->>'resource_key',r.value->>'role',(r.ordinality-1)::int
             FROM jsonb_array_elements($2) WITH ORDINALITY r(value,ordinality)",
        ).bind(id).bind(&definition["blobs"]).execute(&mut *tx).await?;
        let session = get(&mut tx, id, false).await?;
        tx.commit().await?;
        Ok(session.issue_response())
    }

    pub(crate) async fn pending(&self, terminal: Uuid, limit: u8) -> Result<Value, Error> {
        let rows = sqlx::query_as::<
            _,
            (
                Uuid,
                Uuid,
                Uuid,
                String,
                String,
                Uuid,
                String,
                DateTime<Utc>,
                i32,
            ),
        >(
            "SELECT id, script_id,script_version_id,manifest_hash,definition_hash,target_device_id,
                status,expires_at,row_version FROM maa_quick_test_sessions
             WHERE terminal_id=$1 AND status IN ('issued','claimed') AND expires_at>$2
             ORDER BY created_at,id LIMIT $3",
        )
        .bind(terminal)
        .bind(Utc::now())
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        let items = rows
            .into_iter()
            .map(|(id, s, v, m, d, t, status, expires, row)| {
                summary(id, s, v, &m, &d, t, &status, expires, row)
            })
            .collect::<Vec<_>>();
        Ok(json!({"items":items}))
    }

    pub(crate) async fn claim(&self, id: Uuid, terminal: Uuid) -> Result<Value, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let session = get(&mut tx, id, true).await?;
        if session.terminal != terminal {
            return Err(MISSING);
        }
        if session.status == "claimed" {
            return Ok(session.claim_response());
        }
        if session.status == "completed" {
            return Err(Error::maa(
                409,
                "quick_test_session_completed",
                "Quick-test session is already complete",
            ));
        }
        if session.status == "expired" || session.expires <= now {
            if session.status == "issued" {
                expire(&mut tx, &session, now).await?;
                tx.commit().await?;
            }
            return Err(EXPIRED);
        }
        let query=format!(
            "UPDATE maa_quick_test_sessions SET status='claimed',claimed_at=$4,row_version=row_version+1
             WHERE id=$1 AND terminal_id=$2 AND row_version=$3 AND status='issued' AND expires_at>$4
             RETURNING {FIELDS}"
        );
        let row = sqlx::query(&query)
            .bind(id)
            .bind(terminal)
            .bind(session.row_version)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(CONFLICT)?;
        let result = Session::from_row(&row)?.claim_response();
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn control(&self, id: Uuid, terminal: Uuid) -> Result<Value, Error> {
        let row=sqlx::query_as::<_,(String,Option<DateTime<Utc>>)>(
            "SELECT status,cancel_requested_at FROM maa_quick_test_sessions WHERE id=$1 AND terminal_id=$2",
        ).bind(id).bind(terminal).fetch_optional(&self.pool).await?.ok_or(MISSING)?;
        Ok(json!({"status":row.0,"cancel_requested":row.1.is_some()}))
    }

    pub(crate) async fn detail(&self, script: Uuid, id: Uuid) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        let session = get(&mut tx, id, false).await?;
        if session.script != script {
            return Err(MISSING);
        }
        let receipt = if let Some(id) = session.receipt {
            sqlx::query_as::<_,(String,Option<String>,Value)>(
                "SELECT status,error_code,diagnostic FROM maa_script_qualification_receipts WHERE id=$1",
            ).bind(id).fetch_optional(&mut *tx).await?
        } else {
            None
        };
        if session.status == "completed" && receipt.is_none() {
            return Err(RECEIPT_MISSING);
        }
        let selected = session.selected();
        let number = receipt
            .as_ref()
            .and_then(|(_, _, diagnostic)| diagnostic["failed_step"]["number"].as_i64())
            .map(|number| selected.map_or(number, i64::from))
            .filter(|number| (1..=1000).contains(number));
        let failure = receipt
            .as_ref()
            .filter(|(status, _, _)| status == "failed")
            .and_then(|(_, _, diagnostic)| {
                crate::media::task::quick_failure_detail(&session.definition, diagnostic)
            });
        let error = receipt
            .as_ref()
            .and_then(|(_, code, _)| code.as_ref())
            .filter(|code| !code.is_empty())
            .map(|code| code.chars().take(100).collect::<String>());
        let qualification = receipt.map(|(status, _, _)| status);
        tx.commit().await?;
        Ok(
            json!({"session_id":id,"candidate_version_id":session.version,"status":session.status,
            "terminal_id":session.terminal,"target_device_id":session.target,"expires_at":session.expires,
            "completed_at":session.completed,"started_at":session.started,"cancel_requested_at":session.cancel,
            "qualification_status":qualification,"error_code":error,"failed_step_number":number,
            "step_number":selected,"failure_detail":failure}),
        )
    }

    pub(crate) async fn stop(&self, script: Uuid, id: Uuid) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        let session = get(&mut tx, id, true).await?;
        if session.script != script {
            return Err(MISSING);
        }
        if session.cancel.is_none() && matches!(session.status.as_str(), "issued" | "claimed") {
            let changed=sqlx::query(
                "UPDATE maa_quick_test_sessions SET status=CASE WHEN status='issued' THEN 'cancelled' ELSE 'claimed' END,
                    completed_at=CASE WHEN status='issued' THEN $3 ELSE completed_at END,
                    cancel_requested_at=$3,row_version=row_version+1
                 WHERE id=$1 AND row_version=$2 AND status IN ('issued','claimed') AND cancel_requested_at IS NULL",
            ).bind(id).bind(session.row_version).bind(Utc::now()).execute(&mut *tx).await?;
            if changed.rows_affected() != 1 {
                return Err(CONFLICT);
            }
        }
        tx.commit().await?;
        self.detail(script, id).await
    }

    pub(crate) async fn has_script_session(&self, script: Uuid, id: Uuid) -> Result<(), Error> {
        let (found, receipt) = sqlx::query_as::<_, (String, bool)>(
            "SELECT s.status, q.id IS NOT NULL FROM maa_quick_test_sessions s
             LEFT JOIN maa_script_qualification_receipts q ON q.id=s.qualification_receipt_id
             WHERE s.id=$1 AND s.script_id=$2",
        )
        .bind(id)
        .bind(script)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(MISSING)?;
        if found == "completed" && !receipt {
            return Err(RECEIPT_MISSING);
        }
        Ok(())
    }
}

fn validate_key(value: &str, status: u16) -> Result<(), Error> {
    if value
        .trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .is_empty()
        || value.chars().count() > 128
    {
        return Err(Error::maa(
            status,
            "invalid_idempotency_key",
            "Idempotency key must contain 1 to 128 characters",
        ));
    }
    Ok(())
}

async fn require_assignment(
    tx: &mut Transaction<'_, Postgres>,
    input: &Issue,
) -> Result<(), Error> {
    let (service, acceptance) = sqlx::query_as::<_, (String, String)>(
        "SELECT service_status,acceptance_status FROM terminals WHERE id=$1 AND deleted_at IS NULL",
    )
    .bind(input.terminal_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::execution(
        404,
        "terminal_not_found",
        "Terminal not found",
    ))?;
    if service != "online" {
        return Err(Error::execution(
            409,
            "terminal_offline",
            "Terminal is offline",
        ));
    }
    if acceptance != "accepting" {
        return Err(Error::execution(
            409,
            "terminal_not_accepting",
            "Terminal is not accepting quick tests",
        ));
    }
    let (manager, mode) = sqlx::query_as::<_, (Option<Uuid>, String)>(
        "SELECT managing_terminal_id,mode FROM target_devices WHERE id=$1 AND deleted_at IS NULL",
    )
    .bind(input.target_device_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::execution(
        404,
        "target_device_not_found",
        "Target Device not found",
    ))?;
    if !matches!(mode.as_str(), "standalone" | "mounted") || manager != Some(input.terminal_id) {
        return Err(Error::execution(
            409,
            "target_terminal_mismatch",
            "Target device is not managed by the selected terminal",
        ));
    }
    Ok(())
}

async fn authorize(
    tx: &mut Transaction<'_, Postgres>,
    script: Uuid,
    target: Uuid,
) -> Result<(), Error> {
    let application=sqlx::query_scalar::<_,Uuid>(
        "SELECT application_id FROM maa_scripts WHERE id=$1 AND deleted_at IS NULL AND script_type<>'standard'",
    ).bind(script).fetch_optional(&mut **tx).await?
        .ok_or(Error::execution(404,"maa_script_not_found","Maa Script not found"))?;
    let package = sqlx::query_scalar::<_, String>(
        "SELECT package_name FROM maa_applications WHERE id=$1 AND deleted_at IS NULL",
    )
    .bind(application)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::execution(
        404,
        "maa_application_not_found",
        "Maa Application not found",
    ))?;
    let bound=sqlx::query_scalar::<_,bool>(
        "SELECT EXISTS(SELECT 1 FROM maa_application_devices WHERE device_id=$1 AND application_id=$2
           AND package_name=$3 AND deleted_at IS NULL)",
    ).bind(target).bind(application).bind(package).fetch_one(&mut **tx).await?;
    if !bound {
        return Err(Error::execution(
            409,
            "maa_device_not_applicable",
            "This category is not authorized for the phone",
        ));
    }
    Ok(())
}

async fn get(tx: &mut Transaction<'_, Postgres>, id: Uuid, lock: bool) -> Result<Session, Error> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    let query = format!("SELECT {FIELDS} FROM maa_quick_test_sessions WHERE id=$1{lock}");
    let row = sqlx::query(&query)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(MISSING)?;
    Ok(Session::from_row(&row)?)
}

async fn by_key(
    tx: &mut Transaction<'_, Postgres>,
    version: Uuid,
    key: &str,
) -> Result<Option<Session>, Error> {
    let query = format!(
        "SELECT {FIELDS} FROM maa_quick_test_sessions WHERE script_version_id=$1 AND request_idempotency_key=$2"
    );
    let row = sqlx::query(&query)
        .bind(version)
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(Session::from_row).transpose()?)
}

async fn expire(
    tx: &mut Transaction<'_, Postgres>,
    session: &Session,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let changed=sqlx::query(
        "UPDATE maa_quick_test_sessions SET status='expired',completed_at=$3,row_version=row_version+1
         WHERE id=$1 AND row_version=$2 AND status IN ('issued','claimed')",
    ).bind(session.id).bind(session.row_version).bind(now).execute(&mut **tx).await?;
    if changed.rows_affected() != 1 {
        return Err(CONFLICT);
    }
    Ok(())
}

fn select_step(definition: &mut Value, step: i32) -> Result<(), Error> {
    let manifest = &mut definition["manifest"];
    let entry = manifest["entry_definition_key"]
        .as_str()
        .ok_or(BAD_DEFINITION)?
        .to_owned();
    let root = &mut manifest["definitions"][entry];
    let steps = root["steps"].as_array().ok_or(BAD_DEFINITION)?;
    let count = steps.len() as i64;
    let selected = usize::try_from(i64::from(step) - 1)
        .ok()
        .and_then(|index| steps.get(index))
        .ok_or(Error::maa(
            422,
            "invalid_debug_step",
            "Selected step does not exist in this candidate",
        ))?;
    let mut selected = selected.clone();
    selected["step_index"] = json!(1);
    if let Some(wrappers) = selected["wrappers"].as_array_mut() {
        for wrapper in wrappers {
            if wrapper["kind"] == "conditional_skip" {
                if let Some(params) = wrapper["parameters"].as_object_mut() {
                    params.remove("skip_to_step_index");
                }
            }
        }
    }
    let applies = |rule: &Value| {
        let step = i64::from(step);
        if let Some(indexes) = rule.get("step_indexes") {
            return indexes
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item.as_i64() == Some(step)));
        }
        rule["from_step_index"].as_i64().unwrap_or(1) <= step
            && step <= rule["through_step_index"].as_i64().unwrap_or(count)
    };
    let rules = root["independent_rules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|rule| applies(rule))
        .filter_map(|rule| {
            let mut rule = rule.as_object()?.clone();
            rule.remove("from_step_index");
            rule.remove("through_step_index");
            rule.insert("step_indexes".into(), json!([1]));
            Some(Value::Object(rule))
        })
        .collect::<Vec<_>>();
    root["steps"] = json!([selected]);
    root["cleanup_on_finish"] = Value::Bool(false);
    root["independent_rules"] = json!(rules);
    manifest["debug_step_number"] = json!(step);
    definition["manifest_hash"] = json!(al1s_maa::manifest_hash(manifest));
    Ok(())
}
