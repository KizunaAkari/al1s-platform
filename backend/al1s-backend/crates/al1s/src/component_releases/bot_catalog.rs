use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::types::Json;
use uuid::Uuid;

use super::{Component, Release, Releases, Source, verified_qq_index};
use crate::bot_updates::Candidate;
use crate::notification::ApiError;

const SAME_QQ_DATA_FORMAT: &str = "8.1.9,8.3.2";

#[derive(Serialize)]
struct Frozen<'a> {
    id: Uuid,
    version: String,
    compatible_from: &'a str,
    native_version: &'a str,
    registry_digest: &'a str,
    platform_manifest_digest: &'a str,
    runtime_artifact_digest: &'a str,
    runtime_version: &'a str,
    source_url: &'a str,
    source_published_at: Option<DateTime<Utc>>,
    source_notes: &'a str,
}

impl<'a> Frozen<'a> {
    fn from_candidate(candidate: &'a Candidate) -> Self {
        let version = candidate.native_version.as_str();
        Self {
            id: Uuid::new_v4(),
            version: format!("{version}+meme-{}", candidate.runtime_version),
            compatible_from: reviewed_compatibility(version),
            native_version: version,
            registry_digest: &candidate.registry_digest,
            platform_manifest_digest: &candidate.platform_manifest_digest,
            runtime_artifact_digest: &candidate.runtime_artifact_digest,
            runtime_version: &candidate.runtime_version,
            source_url: &candidate.source_url,
            source_published_at: candidate.source_published_at,
            source_notes: &candidate.source_notes,
        }
    }

    fn agrees(&self, release: &Release) -> bool {
        let current = &release.input;
        current.source_kind == Source::Registry
            && current.registry_digest.as_deref() == Some(self.registry_digest)
            && current.platform_manifest_digest.as_deref() == Some(self.platform_manifest_digest)
            && current.runtime_artifact_digest.as_deref() == Some(self.runtime_artifact_digest)
            && current.runtime_version.as_deref() == Some(self.runtime_version)
    }
}

impl Releases {
    pub(crate) async fn freeze_qq_candidates(
        &self,
        candidates: &[Candidate],
    ) -> Result<Value, ApiError> {
        let rows: Vec<_> = candidates
            .iter()
            .take(20)
            .map(Frozen::from_candidate)
            .collect();
        if rows.is_empty() {
            return Ok(json!({"items":[],"next_cursor":null}));
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO component_releases (
              id,component,version,architecture,native_version,compatible_from,data_policy,source_kind,
              state,created_at,row_version,registry_digest,platform_manifest_digest,
              runtime_artifact_digest,runtime_version,source_url,source_published_at,source_notes
            )
            SELECT id,'qq-bot',version,'amd64',native_version,compatible_from,'same-format','registry',
               'draft',now(),1,registry_digest,platform_manifest_digest,runtime_artifact_digest,
               runtime_version,source_url,source_published_at,source_notes
            FROM jsonb_populate_recordset(NULL::component_releases,$1)
            ON CONFLICT (component,version,architecture) DO NOTHING"
        ).bind(Json(&rows)).execute(&mut *tx).await?;
        let names: Vec<_> = rows.iter().map(|row| row.version.as_str()).collect();
        let output = sqlx::query_scalar::<_, Json<Release>>(
            "SELECT to_jsonb(r)-'id'||jsonb_build_object('release_id',r.id) FROM component_releases r
             WHERE component='qq-bot' AND architecture='amd64' AND version=ANY($1)"
        ).bind(names).fetch_all(&mut *tx).await?;
        let frozen: HashMap<_, _> = rows.iter().map(|row| (row.version.as_str(), row)).collect();
        for Json(row) in &output {
            if !frozen
                .get(row.input.version.as_str())
                .is_some_and(|expected| expected.agrees(row))
            {
                return Err(ApiError::Conflict(
                    "qq_candidate_changed",
                    "Upstream or runtime identity changed; existing version is preserved",
                ));
            }
        }
        tx.commit().await?;
        let items: Vec<_> = output.into_iter().map(|row| row.0).collect();
        Ok(json!({"items":items,"next_cursor":null}))
    }

    pub(crate) async fn prepare_qq(
        &self,
        identity: Uuid,
        expected: i32,
    ) -> Result<Value, ApiError> {
        let release = self.get(identity).await?;
        let input = &release.input;
        if input.component != Component::QqBot || input.source_kind != Source::Registry {
            return Err(ApiError::Conflict(
                "qq_candidate_mismatch",
                "Select a registered QQ candidate",
            ));
        }
        if verified_qq_index(&input.native_version)
            .is_none_or(|digest| Some(digest) != input.registry_digest.as_deref())
        {
            return Err(ApiError::Conflict(
                "qq_data_format_unverified",
                "此原生版本的数据格式尚未验证; 当前服务保持原版本",
            ));
        }
        self.publish(identity, expected).await
    }

    pub(crate) async fn bot_versions(
        &self,
        component: Component,
        limit: i64,
        cursor: Option<Uuid>,
    ) -> Result<Value, ApiError> {
        if let Some(cursor) = cursor {
            let present = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM component_releases WHERE id=$1 AND component=$2)",
            )
            .bind(cursor)
            .bind(component.name())
            .fetch_one(&self.pool)
            .await?;
            if !present {
                return Err(ApiError::Missing(
                    "bot_release_cursor_not_found",
                    "Bot Release Cursor not found",
                ));
            }
        }
        let mut rows = sqlx::query_scalar::<_, Json<Release>>(
            "WITH ordered AS NOT MATERIALIZED (
               SELECT r.id,r.created_at,
                 ARRAY[coalesce(n[1]::numeric,-1),coalesce(n[2]::numeric,CASE WHEN n IS NULL THEN -1 ELSE 0 END),
                    coalesce(n[3]::numeric,CASE WHEN n IS NULL THEN -1 ELSE 0 END),
                    CASE WHEN n IS NOT NULL AND strpos(r.native_version,'-')=0 THEN 1 ELSE 0 END] AS native_key,
                 ARRAY[coalesce(p[1]::numeric,-1),coalesce(p[2]::numeric,CASE WHEN p IS NULL THEN -1 ELSE 0 END),
                    coalesce(p[3]::numeric,CASE WHEN p IS NULL THEN -1 ELSE 0 END),
                    CASE WHEN p IS NOT NULL AND strpos(r.runtime_version,'-')=0 THEN 1 ELSE 0 END] AS runtime_key
               FROM component_releases r
               CROSS JOIN LATERAL (
                 SELECT regexp_match(r.native_version, '^[vV]?([0-9]+)(?:[.]([0-9]+))?(?:[.]([0-9]+))?(?:[-+].*)?$') AS n,
                        regexp_match(r.runtime_version, '^[vV]?([0-9]+)(?:[.]([0-9]+))?(?:[.]([0-9]+))?(?:[-+].*)?$') AS p
               ) versions WHERE r.component=$1
             ), page AS (
               SELECT o.* FROM ordered o WHERE $2::uuid IS NULL OR
               (o.native_key,o.runtime_key,o.created_at,o.id) < (
                 SELECT a.native_key,a.runtime_key,a.created_at,a.id FROM ordered a WHERE a.id=$2
               )
               ORDER BY native_key DESC,runtime_key DESC,created_at DESC,id DESC LIMIT $3
             )
             SELECT to_jsonb(r)-'id'||jsonb_build_object('release_id',r.id)
             FROM page JOIN component_releases r ON r.id=page.id
             ORDER BY page.native_key DESC,page.runtime_key DESC,page.created_at DESC,page.id DESC"
        ).bind(component.name()).bind(cursor).bind(limit+1).fetch_all(&self.pool).await?;
        let next = if rows.len() > limit as usize {
            rows.pop();
            rows.last().map(|row| row.0.input.release_id)
        } else {
            None
        };
        let items: Vec<_> = rows.into_iter().map(|row| row.0).collect();
        Ok(json!({"items":items,"next_cursor":next}))
    }
}

pub(super) fn reviewed_compatibility(version: &str) -> &str {
    if verified_qq_index(version).is_some() {
        SAME_QQ_DATA_FORMAT
    } else {
        version
    }
}
