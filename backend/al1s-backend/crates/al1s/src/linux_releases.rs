use std::sync::LazyLock;

use chrono::{DateTime, TimeDelta, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use uuid::Uuid;

use crate::component_releases::{ARCHIVE_TYPE, MAX_RANGE};
use crate::notification::ApiError;
use crate::storage::Storage;

mod publication;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/linux_release_catalog.rs"]
mod tests;

const RECORD: &str =
    "to_jsonb(r)-ARRAY['id','staging_cleanup_at']||jsonb_build_object('release_id',r.id)";
const MISSING: ApiError = ApiError::Missing("linux_release_not_found", "Linux Release not found");
const PUBLISHED_MISSING: ApiError = ApiError::Missing(
    "published_linux_release_not_found",
    "Published Linux Release not found",
);

#[derive(Clone)]
pub(crate) struct LinuxReleases {
    pool: PgPool,
    storage: Storage,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    release_id: Uuid,
    version: String,
    #[serde(default)]
    architecture: Architecture,
    size_bytes: i64,
    sha256: String,
    candidate_image: String,
    expected_image_id: String,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Architecture {
    #[default]
    Arm64,
}

impl Input {
    pub(crate) fn valid(&self) -> bool {
        static VERSION: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9._-]{0,63}\z").unwrap());
        static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\Aal1s-terminal(?:-next)?:[A-Za-z0-9][A-Za-z0-9._-]{0,127}\z").unwrap()
        });
        let hash = |value: &str| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        VERSION.is_match(&self.version)
            && IMAGE.is_match(&self.candidate_image)
            && hash(&self.sha256)
            && self
                .expected_image_id
                .strip_prefix("sha256:")
                .is_some_and(hash)
            && (1..=5 * 1024_i64.pow(3)).contains(&self.size_bytes)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Draft,
    Queued,
    Verifying,
    Published,
    Failed,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Queued => "queued",
            Self::Verifying => "verifying",
            Self::Published => "published",
            Self::Failed => "failed",
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Release {
    #[serde(flatten)]
    input: Input,
    state: State,
    created_at: DateTime<Utc>,
    published_at: Option<DateTime<Utc>>,
    error_code: Option<String>,
    blob_id: Option<Uuid>,
    row_version: i32,
    #[serde(skip_serializing)]
    lease_until: Option<DateTime<Utc>>,
}

impl Release {
    pub(crate) fn wire(self) -> Value {
        json!(self)
    }
}

impl LinuxReleases {
    pub(crate) fn new(pool: PgPool, storage: Storage) -> Self {
        Self { pool, storage }
    }

    pub(crate) async fn create(&self, input: Input) -> Result<Value, ApiError> {
        if matches!(
            input.candidate_image.as_str(),
            "al1s-terminal-next:stable" | "al1s-terminal-next:rollback"
        ) {
            return Err(ApiError::Invalid(
                "reserved_image_tag",
                "Use an immutable candidate image tag",
            ));
        }
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query_scalar::<_, Json<Release>>(&format!(
            "INSERT INTO linux_releases AS r (
                id,version,architecture,size_bytes,sha256,candidate_image,expected_image_id,state,created_at,row_version
             ) VALUES ($1,$2,'arm64',$3,$4,$5,$6,'draft',now(),1)
             ON CONFLICT DO NOTHING RETURNING {RECORD}"
        )).bind(input.release_id).bind(&input.version).bind(input.size_bytes).bind(&input.sha256)
          .bind(&input.candidate_image).bind(&input.expected_image_id).fetch_optional(&mut *tx).await?;
        if let Some(Json(row)) = row {
            audit(&mut tx, &row).await?;
            tx.commit().await?;
            return Ok(row.wire());
        }
        tx.rollback().await?;
        match self.find(input.release_id).await? {
            Some(previous) if previous.input == input => Ok(previous.wire()),
            _ => Err(ApiError::Conflict(
                "release_identity_conflict",
                "Release identity or version exists",
            )),
        }
    }

    pub(crate) async fn list(&self, offset: i64, limit: i64) -> Result<Value, ApiError> {
        let rows = sqlx::query_scalar::<_, Json<Release>>(&format!(
            "SELECT {RECORD} FROM linux_releases r ORDER BY created_at DESC,id DESC OFFSET $1 LIMIT $2",
        )).bind(offset).bind(limit).fetch_all(&self.pool).await?;
        Ok(json!({"items":rows.into_iter().map(|row| row.0).collect::<Vec<_>>()}))
    }

    pub(crate) async fn get(&self, id: Uuid) -> Result<Release, ApiError> {
        self.find(id).await?.ok_or(MISSING)
    }

    async fn find(&self, id: Uuid) -> Result<Option<Release>, sqlx::Error> {
        Ok(sqlx::query_scalar::<_, Json<Release>>(&format!(
            "SELECT {RECORD} FROM linux_releases r WHERE id=$1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .map(|row| row.0))
    }

    pub(crate) async fn upload(&self, id: Uuid) -> Result<Value, ApiError> {
        let row = self.get(id).await?;
        if !matches!(row.state, State::Draft | State::Failed) {
            return Err(ApiError::Conflict(
                "release_upload_closed",
                "Release is already queued or published",
            ));
        }
        let signed = self
            .storage
            .presign_upload(
                &staging_key(id),
                ARCHIVE_TYPE,
                &row.input.sha256,
                TimeDelta::hours(1),
            )
            .await
            .map_err(|_| ApiError::Incomplete)?;
        Ok(json!(signed))
    }

    pub(crate) async fn enqueue(&self, id: Uuid, expected: i32) -> Result<Value, ApiError> {
        let mut tx = self.pool.begin().await?;
        let row = lock(&mut tx, id).await?.ok_or(MISSING)?;
        if matches!(
            row.state,
            State::Queued | State::Verifying | State::Published
        ) {
            return Ok(row.wire());
        }
        if row.row_version != expected {
            return Err(ApiError::Conflict(
                "release_changed",
                "Refresh the release before publishing",
            ));
        }
        let Json(updated) = sqlx::query_scalar::<_, Json<Release>>(&format!(
            "UPDATE linux_releases AS r SET state='queued',error_code=NULL,row_version=row_version+1
             WHERE id=$1 RETURNING {RECORD}",
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        audit(&mut tx, &updated).await?;
        tx.commit().await?;
        Ok(updated.wire())
    }

    pub(crate) async fn published(&self, id: Uuid) -> Result<(Release, String), ApiError> {
        let (Json(release), key) = sqlx::query_as::<_,(Json<Release>,String)>(&format!(
            "SELECT {RECORD},b.object_key FROM linux_releases r JOIN blob_objects b ON b.id=r.blob_id
             WHERE r.id=$1 AND r.state='published' AND b.status='ready'",
        )).bind(id).fetch_optional(&self.pool).await?.ok_or(PUBLISHED_MISSING)?;
        Ok((release, key))
    }

    pub(crate) async fn read_range(
        &self,
        id: Uuid,
        start: i64,
        end: i64,
    ) -> Result<(Vec<u8>, i64, String), ApiError> {
        let (release, key) = self.published(id).await?;
        let size = release.input.size_bytes;
        if start < 0 || start > end || end >= size || end - start >= MAX_RANGE {
            return Err(ApiError::Invalid(
                "invalid_release_range",
                "Request at most 4 MiB within file",
            ));
        }
        let content = self
            .storage
            .get_range(&key, start, end)
            .await
            .map_err(|_| ApiError::Incomplete)?;
        Ok((content, size, release.input.sha256))
    }
}

async fn lock(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<Release>, sqlx::Error> {
    Ok(sqlx::query_scalar::<_, Json<Release>>(&format!(
        "SELECT {RECORD} FROM linux_releases r WHERE id=$1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .map(|row| row.0))
}

async fn audit(tx: &mut Transaction<'_, Postgres>, row: &Release) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
         VALUES (gen_random_uuid(),'system',$1,'linux_release',$2,$2,$3,'Linux release state recorded','platform')",
    ).bind(format!("linux.release.{}",row.state.name())).bind(row.input.release_id)
      .bind(json!({"version":row.input.version,"state":row.state})).execute(&mut **tx).await?;
    Ok(())
}

fn staging_key(id: Uuid) -> String {
    format!("linux-release-uploads/{id}")
}
