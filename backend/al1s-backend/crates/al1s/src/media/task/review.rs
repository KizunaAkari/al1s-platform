use std::collections::{HashMap, HashSet};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use super::{
    Error, File, Store,
    diagnostics::{self, Capture},
    file,
};
use crate::media::retention::REVOKE_ARTIFACTS;

const SCREENSHOT_MISSING: Error = Error::Missing(
    "failure_screenshot_not_found",
    "Failure Screenshot not found",
);
const SCREENSHOT_NOT_READY: Error = Error::Missing(
    "failure_screenshot_not_ready_not_found",
    "Failure Screenshot Not Ready not found",
);
const UNKNOWN_STATE: Error = Error::Conflict(
    "screenshot_state_unknown",
    "Screenshot state is not confirmed",
);
const DOWNLOAD_REQUIRED: Error = Error::Conflict(
    "screenshot_download_required",
    "Download all failure screenshots first",
);
const PAGE: usize = 20;

#[cfg(test)]
#[path = "../../../../../../../automation-tests/rust/task_media_review.rs"]
mod tests;

struct Report {
    id: Uuid,
    terminal: Uuid,
    confirmed: bool,
    diagnostic: Option<Value>,
}

struct AttemptReport {
    confirmed: bool,
    recorded_captures: Vec<Capture>,
    diagnostic: Value,
}

impl Store {
    pub(crate) async fn details(
        &self,
        task: Uuid,
        cursor: Option<Uuid>,
        execution: Option<Uuid>,
    ) -> Result<Value, Error> {
        let rows = sqlx::query(
            "SELECT a.id AS attempt_id,a.execution_id,a.attempt_no,a.status,a.result,a.error_code,
               a.failure_phase,a.ended_at,t.source_module,s.manifest,l.id AS lineup_record_id
             FROM task_requests t LEFT JOIN executions e ON e.task_request_id=t.id
             LEFT JOIN execution_attempts a ON a.execution_id=e.id
             LEFT JOIN execution_snapshots s ON s.execution_id=e.id
             LEFT JOIN lineup_recognitions l ON l.task_id=t.id AND t.source_module='lineup'
             WHERE t.id=$1 AND t.deleted_at IS NULL AND ($2::uuid IS NULL OR a.id>$2)
               AND ($3::uuid IS NULL OR e.id=$3)
             ORDER BY a.id LIMIT 21",
        )
        .bind(task)
        .bind(cursor)
        .bind(execution)
        .fetch_all(&self.pool)
        .await?;
        let source = rows
            .first()
            .map(|row| row.try_get::<String, _>("source_module"))
            .transpose()?;
        let mut lineup = None;
        let mut attempts = Vec::with_capacity(PAGE + 1);
        for row in &rows {
            if lineup.is_none() {
                lineup = row.try_get::<Option<Uuid>, _>("lineup_record_id")?;
            }
            if let Some(id) = row.try_get::<Option<Uuid>, _>("attempt_id")? {
                attempts.push((id, row));
            }
        }
        let next_cursor = attempts.get(PAGE).map(|_| attempts[PAGE - 1].0);
        attempts.truncate(PAGE);
        let now = Utc::now();
        let cutoff = now - TimeDelta::days(30);
        let ids = attempts.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let (mut reports, expired) = self.project_reports(&ids).await?;
        let mut items = Vec::with_capacity(attempts.len());
        for (id, row) in attempts {
            let report = reports.remove(&id);
            let confirmed = report.as_ref().is_some_and(|report| report.confirmed);
            let ended = row.try_get::<Option<DateTime<Utc>>, _>("ended_at")?;
            let too_old = ended.is_some_and(|ended| ended <= cutoff);
            let (diagnostic, captures) =
                if let Some(report) = report.filter(|_| !confirmed && !too_old) {
                    (report.diagnostic, report.recorded_captures)
                } else {
                    (Value::Null, Vec::new())
                };
            let unavailable = expired.get(&id);
            let is_expired = |image: &Uuid| unavailable.is_some_and(|ids| ids.contains(image));
            let mut details = diagnostics::details(&diagnostic);
            let manifest = if source.as_deref() == Some("maa") {
                row.try_get::<Option<Value>, _>("manifest")?
            } else {
                None
            };
            let evidence = diagnostics::frozen_evidence(
                manifest.as_ref().unwrap_or(&Value::Null),
                &diagnostic,
            );
            for detail in &mut details {
                if let Some(image) = detail.screenshot_id {
                    if is_expired(&image) {
                        detail.screenshot_id = None;
                        detail.screenshot_error = Some("截图上传已失效或原图已过期".to_owned());
                    } else {
                        detail.recognition_geometry = evidence.geometries.get(&image).cloned();
                    }
                }
            }
            let screenshot_refs = captures
                .into_iter()
                .filter(|item| !is_expired(&item.artifact_id))
                .collect::<Vec<_>>();
            let no_screenshot = !details.is_empty()
                && details
                    .iter()
                    .all(|d| d.screenshot_id.is_none() && d.screenshot_error.is_some());
            items.push(json!({
                "attempt_id":id,"execution_id":row.try_get::<Uuid,_>("execution_id")?,
                "attempt_no":row.try_get::<i32,_>("attempt_no")?,"status":row.try_get::<&str,_>("status")?,
                "result":row.try_get::<Option<&str>,_>("result")?,"error_code":row.try_get::<Option<&str>,_>("error_code")?,
                "failure_phase":row.try_get::<Option<&str>,_>("failure_phase")?,
                "confirmed":confirmed,"expired":too_old,"no_screenshot":no_screenshot,"details":details,
                "screenshots":screenshot_refs,"recognition_failures":evidence.recognition,"failure_contexts":evidence.contexts,
            }));
        }
        Ok(
            json!({"items":items,"next_cursor":next_cursor,"source_module":source,"lineup_record_id":lineup}),
        )
    }

    async fn project_reports(
        &self,
        ids: &[Uuid],
    ) -> Result<(HashMap<Uuid, AttemptReport>, HashMap<Uuid, HashSet<Uuid>>), sqlx::Error> {
        let mut reports = HashMap::new();
        let mut expired: HashMap<Uuid, HashSet<Uuid>> = HashMap::new();
        if ids.is_empty() {
            return Ok((reports, expired));
        }
        let rows=sqlx::query_as::<_,(Uuid,Uuid,Option<DateTime<Utc>>,Option<Value>)>(
            "SELECT DISTINCT ON (attempt_id) attempt_id,terminal_id,detail_confirmed_at,result_diagnostic
             FROM terminal_reports WHERE attempt_id=ANY($1) AND report_kind='attempt_result' AND disposition='accepted'
             ORDER BY attempt_id,received_at DESC,report_id",
        ).bind(ids).fetch_all(&self.pool).await?;
        let (mut owners, mut terminals, mut references) = (Vec::new(), Vec::new(), Vec::new());
        for (owner, terminal, confirmed, diagnostic) in rows {
            let diagnostic = diagnostic.unwrap_or(Value::Null);
            let captures = diagnostics::captures(&diagnostic);
            for capture in &captures {
                owners.push(owner);
                terminals.push(terminal);
                references.push(capture.artifact_id);
            }
            reports.insert(
                owner,
                AttemptReport {
                    confirmed: confirmed.is_some(),
                    recorded_captures: captures,
                    diagnostic,
                },
            );
        }
        if !references.is_empty() {
            let rows=sqlx::query_as::<_,(Uuid,Uuid)>(
                "SELECT k.owner_id,k.artifact_id
                 FROM unnest($1::uuid[], $2::uuid[], $3::uuid[]) k(owner_id,terminal_id,artifact_id)
                 JOIN terminal_artifacts a ON a.owner_id=k.owner_id AND a.terminal_id=k.terminal_id
                    AND a.owner_kind='formal_attempt' AND a.artifact_kind='screenshot'
                    AND (a.id=k.artifact_id OR a.idempotency_key=k.artifact_id::text)
                 GROUP BY k.owner_id,k.artifact_id HAVING count(*)=1 AND bool_and(a.status='expired')",
            ).bind(&owners).bind(&terminals).bind(&references).fetch_all(&self.pool).await?;
            for (attempt, artifact) in rows {
                expired.entry(attempt).or_default().insert(artifact);
            }
        }
        Ok((reports, expired))
    }

    pub(super) async fn screenshot(
        &self,
        task: Uuid,
        attempt: Uuid,
        artifact: Uuid,
    ) -> Result<File, Error> {
        let mut tx = self.pool.begin().await?;
        let report = load(&mut tx, task, attempt, Utc::now(), false).await?;
        ensure_screenshot(&report, artifact)?;
        let (_, _, file) = screenshot_blob(&mut tx, attempt, report.terminal, artifact).await?;
        tx.commit().await?;
        Ok(file)
    }

    pub(super) async fn downloaded(
        &self,
        task: Uuid,
        attempt: Uuid,
        artifact: Uuid,
        expected: &File,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        let now = Utc::now();
        let report = load(&mut tx, task, attempt, now, false).await?;
        ensure_screenshot(&report, artifact)?;
        let (id, blob, file) = screenshot_blob(&mut tx, attempt, report.terminal, artifact).await?;
        if &file != expected {
            return Err(Error::Transfer);
        }
        let changed=sqlx::query(
            "UPDATE terminal_artifacts SET downloaded_at=$3 WHERE id=$1 AND blob_id=$2 AND status='ready'",
        ).bind(id).bind(blob).bind(now).execute(&mut *tx).await?;
        if changed.rows_affected() != 1 {
            return Err(SCREENSHOT_NOT_READY);
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn confirm(&self, task: Uuid, attempt: Uuid) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        let lineup = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM lineup_recognitions WHERE task_id=$1)",
        )
        .bind(task)
        .fetch_one(&mut *tx)
        .await?;
        if lineup {
            return Err(Error::Conflict(
                "lineup_evidence_retained",
                "阵容原始结果保留, 请使用纠错与标注处理",
            ));
        }
        let now = Utc::now();
        let report = load(&mut tx, task, attempt, now, true).await?;
        if report.confirmed {
            tx.commit().await?;
            return Ok(());
        }
        let diagnostic = report.diagnostic.as_ref().unwrap_or(&Value::Null);
        let detail = diagnostics::details(diagnostic);
        if detail.is_empty()
            || detail
                .iter()
                .any(|piece| piece.screenshot_id.is_none() && piece.screenshot_error.is_none())
        {
            return Err(UNKNOWN_STATE);
        }
        let required = detail
            .iter()
            .filter_map(|piece| piece.screenshot_id)
            .collect::<HashSet<_>>();
        let refs = diagnostics::capture_ids(diagnostic).collect::<Vec<_>>();
        let aliases = refs.iter().map(Uuid::to_string).collect::<Vec<_>>();
        let artifacts = if refs.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as::<_,(Uuid,String,String,Option<DateTime<Utc>>)>(
                "SELECT id,idempotency_key,status,downloaded_at FROM terminal_artifacts
                 WHERE owner_id=$1 AND terminal_id=$2 AND owner_kind='formal_attempt' AND artifact_kind='screenshot'
                   AND (id=ANY($3) OR idempotency_key=ANY($4))
                 ORDER BY id FOR UPDATE",
            ).bind(attempt).bind(report.terminal).bind(&refs).bind(&aliases).fetch_all(&mut *tx).await?
        };
        require_downloads(&required, &artifacts)?;
        sqlx::query(
            "UPDATE terminal_reports SET result_diagnostic=NULL,detail_confirmed_at=$3
             WHERE terminal_id=$1 AND report_id=$2",
        )
        .bind(report.terminal)
        .bind(report.id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let artifacts = artifacts.iter().map(|(id, ..)| *id).collect::<Vec<_>>();
        if !artifacts.is_empty() {
            let query = format!(
                "WITH candidate AS (
                    SELECT id,blob_id FROM terminal_artifacts WHERE id=ANY($2)
                ), {REVOKE_ARTIFACTS}"
            );
            sqlx::query(&query)
                .bind(now)
                .bind(&artifacts)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

fn require_downloads(
    required: &HashSet<Uuid>,
    artifacts: &[(Uuid, String, String, Option<DateTime<Utc>>)],
) -> Result<(), Error> {
    let mut matches = HashMap::with_capacity(required.len());
    let mut rows = HashSet::with_capacity(required.len());
    for (id, key, status, downloaded) in artifacts {
        let alias = key
            .parse::<Uuid>()
            .ok()
            .filter(|alias| alias != id && alias.to_string() == *key);
        for reference in std::iter::once(*id)
            .chain(alias)
            .filter(|id| required.contains(id))
        {
            let present = status == "expired" || (status == "ready" && downloaded.is_some());
            if !present || matches.insert(reference, *id).is_some() || !rows.insert(*id) {
                return Err(DOWNLOAD_REQUIRED);
            }
        }
    }
    if matches.len() != required.len() {
        return Err(DOWNLOAD_REQUIRED);
    }
    Ok(())
}

async fn load(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    attempt: Uuid,
    now: DateTime<Utc>,
    failure_only: bool,
) -> Result<Report, Error> {
    let (result,ended)=sqlx::query_as::<_,(Option<String>,Option<DateTime<Utc>>)>(
        "SELECT a.result,a.ended_at FROM execution_attempts a JOIN executions e ON e.id=a.execution_id
         JOIN task_requests t ON t.id=e.task_request_id
         WHERE t.id=$1 AND t.deleted_at IS NULL AND a.id=$2",
    ).bind(task).bind(attempt).fetch_optional(&mut **tx).await?
        .ok_or(Error::Missing("task_attempt_not_found","Task Attempt not found"))?;
    let (id, terminal, confirmed, diagnostic) = sqlx::query_as::<
        _,
        (Uuid, Uuid, Option<DateTime<Utc>>, Option<Value>),
    >(
        "SELECT report_id,terminal_id,detail_confirmed_at,result_diagnostic FROM terminal_reports
         WHERE attempt_id=$1 AND report_kind='attempt_result' AND disposition='accepted'
         ORDER BY received_at DESC,report_id LIMIT 1 FOR UPDATE",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await?
    .filter(|_| !failure_only || result.as_deref() == Some("failure"))
    .ok_or(Error::Missing(
        "failure_detail_not_found",
        "Failure Detail not found",
    ))?;
    if ended.is_none_or(|ended| ended <= now - TimeDelta::days(30)) {
        return Err(Error::Missing(
            "failure_detail_expired_not_found",
            "Failure Detail Expired not found",
        ));
    }
    Ok(Report {
        id,
        terminal,
        confirmed: confirmed.is_some(),
        diagnostic,
    })
}

fn ensure_screenshot(report: &Report, artifact: Uuid) -> Result<(), Error> {
    if report.confirmed
        || report
            .diagnostic
            .as_ref()
            .is_none_or(|diag| !diagnostics::capture_ids(diag).any(|id| id == artifact))
    {
        return Err(SCREENSHOT_MISSING);
    }
    Ok(())
}

async fn screenshot_blob(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    terminal: Uuid,
    artifact: Uuid,
) -> Result<(Uuid, Uuid, File), Error> {
    let rows = sqlx::query_as::<_, (Uuid, Uuid, String, String, i64, String)>(
        "SELECT a.id,b.id,a.file_name,b.sha256,b.size_bytes,b.object_key FROM terminal_artifacts a
         JOIN blob_objects b ON b.id=a.blob_id AND b.status='ready'
         WHERE (a.id=$3 OR a.idempotency_key=$3::uuid::text) AND a.terminal_id=$2 AND a.owner_id=$1
           AND a.owner_kind='formal_attempt' AND a.artifact_kind='screenshot' AND a.status='ready'
         LIMIT 2",
    )
    .bind(attempt)
    .bind(terminal)
    .bind(artifact)
    .fetch_all(&mut **tx)
    .await?;
    let [(id, blob, name, sha, size, key)] = rows.try_into().map_err(|_| SCREENSHOT_NOT_READY)?;
    Ok((id, blob, file((name, sha, size, key))))
}
