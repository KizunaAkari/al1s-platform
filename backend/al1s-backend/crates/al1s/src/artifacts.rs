use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use crate::storage::{ArtifactError, PresignedUpload, Storage, same_media_type};

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/artifacts.rs"]
mod artifact_tests;

const UPLOAD_TTL: TimeDelta = TimeDelta::minutes(15);
const COLUMNS: &str = "id, owner_kind, owner_id, artifact_kind, file_name, expected_sha256,
    expected_size_bytes, media_type, object_key, status, expires_at, completed_at, blob_id, row_version";

#[derive(Debug)]
pub(crate) enum Error {
    Invalid(&'static str, &'static str),
    Conflict(&'static str, &'static str),
    Missing(&'static str, &'static str),
    Database(sqlx::Error),
    Storage(ArtifactError),
}

impl From<sqlx::Error> for Error {
    fn from(value: sqlx::Error) -> Self {
        Self::Database(value)
    }
}
impl From<ArtifactError> for Error {
    fn from(value: ArtifactError) -> Self {
        Self::Storage(value)
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OwnerKind {
    FormalAttempt,
    QuickTest,
}

impl OwnerKind {
    fn key(self) -> &'static str {
        match self {
            Self::FormalAttempt => "formal_attempt",
            Self::QuickTest => "quick_test",
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ArtifactKind {
    Screenshot,
    Video,
    Log,
    Diagnostic,
}

impl ArtifactKind {
    fn key(self) -> &'static str {
        match self {
            Self::Screenshot => "screenshot",
            Self::Video => "video",
            Self::Log => "log",
            Self::Diagnostic => "diagnostic",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Create {
    pub owner_kind: OwnerKind,
    pub owner_id: Uuid,
    pub artifact_kind: ArtifactKind,
    pub file_name: String,
    pub sha256: String,
    pub size_bytes: i64,
    pub media_type: String,
}

impl Create {
    fn validate(&self, idempotency_key: &str) -> Result<(), Error> {
        if !(1..=255).contains(&self.file_name.trim().chars().count())
            || self.file_name.contains(['/', '\\'])
        {
            return Err(Error::Invalid(
                "invalid_artifact_name",
                "Artifact name is invalid",
            ));
        }
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err(Error::Invalid(
                "invalid_artifact_hash",
                "Artifact SHA-256 is invalid",
            ));
        }
        if !(0..=5 * 1024i64.pow(3)).contains(&self.size_bytes) {
            return Err(Error::Invalid(
                "invalid_artifact_size",
                "Artifact size is invalid",
            ));
        }
        if !(1..=255).contains(&self.media_type.trim().chars().count()) {
            return Err(Error::Invalid(
                "invalid_artifact_media_type",
                "Media type is invalid",
            ));
        }
        if !(1..=128).contains(&idempotency_key.trim().chars().count()) {
            return Err(Error::Invalid(
                "invalid_idempotency_key",
                "Idempotency key is invalid",
            ));
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub(crate) struct Artifact {
    pub artifact_id: Uuid,
    owner_kind: String,
    owner_id: Uuid,
    artifact_kind: String,
    file_name: String,
    sha256: String,
    size_bytes: i64,
    media_type: String,
    #[serde(skip)]
    object_key: String,
    status: String,
    expires_at: DateTime<Utc>,
    completed_at: Option<DateTime<Utc>>,
    blob_id: Option<Uuid>,
    row_version: i32,
}

impl Artifact {
    fn decode(row: PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            artifact_id: row.try_get("id")?,
            owner_kind: row.try_get("owner_kind")?,
            owner_id: row.try_get("owner_id")?,
            artifact_kind: row.try_get("artifact_kind")?,
            file_name: row.try_get("file_name")?,
            sha256: row.try_get("expected_sha256")?,
            size_bytes: row.try_get("expected_size_bytes")?,
            media_type: row.try_get("media_type")?,
            object_key: row.try_get("object_key")?,
            status: row.try_get("status")?,
            expires_at: row.try_get("expires_at")?,
            completed_at: row.try_get("completed_at")?,
            blob_id: row.try_get("blob_id")?,
            row_version: row.try_get("row_version")?,
        })
    }

    fn same_request(&self, body: &Create) -> bool {
        self.owner_kind == body.owner_kind.key()
            && self.owner_id == body.owner_id
            && self.artifact_kind == body.artifact_kind.key()
            && self.file_name == body.file_name
            && self.sha256 == body.sha256
            && self.size_bytes == body.size_bytes
            && same_media_type(&self.media_type, &body.media_type)
    }

    pub(crate) fn ready(&self) -> bool {
        self.status == "ready"
    }

    fn require_pending(&self, now: DateTime<Utc>) -> Result<(), Error> {
        if self.status != "pending" || self.expires_at <= now {
            Err(Error::Conflict(
                "artifact_upload_expired",
                "Artifact upload session has expired",
            ))
        } else {
            Ok(())
        }
    }
}

const MISSING: Error = Error::Missing("artifact_upload_not_found", "Artifact Upload not found");
const STALE: Error = Error::Conflict(
    "artifact_upload_conflict",
    "Artifact upload changed concurrently",
);
const BLOB_STALE: Error = Error::Conflict("blob_state_conflict", "Artifact Blob changed");

#[derive(Clone)]
pub(crate) struct Uploads {
    pool: PgPool,
    storage: Storage,
}

impl Uploads {
    pub(crate) fn new(pool: PgPool, storage: Storage) -> Self {
        Self { pool, storage }
    }

    pub(crate) async fn get(&self, terminal: Uuid, artifact: Uuid) -> Result<Artifact, Error> {
        let sql =
            format!("SELECT {COLUMNS} FROM terminal_artifacts WHERE id = $1 AND terminal_id = $2");
        let row = sqlx::query(&sql)
            .bind(artifact)
            .bind(terminal)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(MISSING)?;
        Ok(Artifact::decode(row)?)
    }

    pub(crate) async fn create(
        &self,
        terminal: Uuid,
        request_key: &str,
        body: Create,
    ) -> Result<Artifact, Error> {
        body.validate(request_key)?;
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        lock(&mut tx, format!("artifact:{terminal}:{request_key}")).await?;
        let sql = format!(
            "SELECT {COLUMNS} FROM terminal_artifacts
            WHERE terminal_id = $1 AND idempotency_key = $2"
        );
        let existing = sqlx::query(&sql)
            .bind(terminal)
            .bind(request_key)
            .fetch_optional(&mut *tx)
            .await?
            .map(Artifact::decode)
            .transpose()?;
        let artifact = if let Some(existing) = existing {
            if !existing.same_request(&body) {
                return Err(Error::Conflict(
                    "artifact_idempotency_conflict",
                    "Idempotency key was reused for a different artifact",
                ));
            }
            if existing.status == "pending" && existing.expires_at <= now {
                let sql = format!(
                    "UPDATE terminal_artifacts SET expires_at = $3, row_version = row_version + 1
                    WHERE id = $1 AND row_version = $2 AND status = 'pending' RETURNING {COLUMNS}"
                );
                let row = sqlx::query(&sql)
                    .bind(existing.artifact_id)
                    .bind(existing.row_version)
                    .bind(now + UPLOAD_TTL)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or(STALE)?;
                Artifact::decode(row)?
            } else {
                existing
            }
        } else {
            let sql = match body.owner_kind {
                OwnerKind::FormalAttempt => "SELECT EXISTS (SELECT 1 FROM task_packages
                    WHERE terminal_id = $1 AND attempt_id = $2 AND status IN ('available','accepted'))",
                OwnerKind::QuickTest => "SELECT EXISTS (SELECT 1 FROM maa_quick_test_sessions
                    WHERE terminal_id = $1 AND id = $2 AND status IN ('claimed','completed'))",
            };
            if !sqlx::query_scalar::<_, bool>(sql)
                .bind(terminal)
                .bind(body.owner_id)
                .fetch_one(&mut *tx)
                .await?
            {
                return Err(Error::Missing(
                    "artifact_owner_not_found",
                    "Artifact Owner not found",
                ));
            }
            let id = Uuid::new_v4();
            let sql = format!("INSERT INTO terminal_artifacts
                (id, terminal_id, owner_kind, owner_id, artifact_kind, file_name, expected_sha256,
                 expected_size_bytes, media_type, object_key, status, idempotency_key, expires_at, created_at, row_version)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'pending',$11,$12,$13,1) RETURNING {COLUMNS}");
            let row = sqlx::query(&sql)
                .bind(id)
                .bind(terminal)
                .bind(body.owner_kind.key())
                .bind(body.owner_id)
                .bind(body.artifact_kind.key())
                .bind(body.file_name)
                .bind(body.sha256)
                .bind(body.size_bytes)
                .bind(body.media_type)
                .bind(format!("artifacts/{terminal}/{id}"))
                .bind(request_key)
                .bind(now + UPLOAD_TTL)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?;
            Artifact::decode(row)?
        };
        tx.commit().await?;
        Ok(artifact)
    }

    pub(crate) async fn instructions(
        &self,
        artifact: &Artifact,
    ) -> Result<Option<PresignedUpload>, Error> {
        if artifact.ready() {
            return Ok(None);
        }
        let now = Utc::now();
        artifact.require_pending(now)?;
        Ok(Some(
            self.storage
                .presign_upload(
                    &artifact.object_key,
                    &artifact.media_type,
                    &artifact.sha256,
                    artifact.expires_at - now,
                )
                .await?,
        ))
    }

    pub(crate) async fn complete(&self, terminal: Uuid, id: Uuid) -> Result<Artifact, Error> {
        let artifact = self.get(terminal, id).await?;
        if artifact.ready() {
            return Ok(artifact);
        }
        let now = Utc::now();
        artifact.require_pending(now)?;
        let blob = Uuid::new_v4();
        let object = format!("verified-artifacts/{blob}");
        // A committed recovery job precedes any external S3 I/O.
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO blob_objects (id, sha256, size_bytes, media_type, object_key, status, row_version)
            VALUES ($1, $2, $3, $4, $5, 'pending', 1)")
            .bind(blob).bind(&artifact.sha256).bind(artifact.size_bytes).bind(&artifact.media_type)
            .bind(&object).execute(&mut *tx).await?;
        schedule(&mut tx, blob, now + TimeDelta::hours(24)).await?;
        tx.commit().await?;

        let result = match self
            .storage
            .finalize_artifact(
                &artifact.object_key,
                &object,
                artifact.size_bytes,
                &artifact.sha256,
                &artifact.media_type,
            )
            .await
        {
            Ok(()) => self.publish(terminal, id, blob).await,
            Err(error) => Err(error.into()),
        };
        let mut tx = self.pool.begin().await?;
        if quarantine(&mut tx, blob).await? {
            schedule(&mut tx, blob, Utc::now() + TimeDelta::hours(1)).await?;
        }
        tx.commit().await?;
        result
    }

    async fn publish(&self, terminal: Uuid, id: Uuid, uploaded: Uuid) -> Result<Artifact, Error> {
        let mut tx = self.pool.begin().await?;
        let sql = format!(
            "SELECT {COLUMNS} FROM terminal_artifacts
            WHERE id = $1 AND terminal_id = $2 FOR UPDATE"
        );
        let art = Artifact::decode(
            sqlx::query(&sql)
                .bind(id)
                .bind(terminal)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(MISSING)?,
        )?;
        if art.ready() {
            tx.commit().await?;
            return Ok(art);
        }
        lock_blob_digest(&mut tx, &art.sha256).await?;
        let now = Utc::now();
        art.require_pending(now)?;
        let existing = sqlx::query_as::<_, (Uuid, i64, String)>(
            "SELECT id, size_bytes, media_type FROM blob_objects WHERE sha256 = $1 AND status = 'ready'",
        ).bind(&art.sha256).fetch_optional(&mut *tx).await?;
        let target = if let Some((id, size, media_type)) = existing {
            if size != art.size_bytes || !same_media_type(&media_type, &art.media_type) {
                return Err(Error::Conflict(
                    "artifact_blob_metadata_conflict",
                    "Existing Blob metadata differs from the artifact request",
                ));
            }
            if !quarantine(&mut tx, uploaded).await? {
                return Err(BLOB_STALE);
            }
            schedule(&mut tx, uploaded, now).await?;
            id
        } else {
            let updated = sqlx::query("UPDATE blob_objects SET status = 'ready', ready_at = $2, row_version = row_version + 1
                WHERE id = $1 AND row_version = 1 AND status = 'pending'")
                .bind(uploaded).bind(now).execute(&mut *tx).await?;
            if updated.rows_affected() != 1 {
                return Err(BLOB_STALE);
            }
            uploaded
        };
        let sql = format!("UPDATE terminal_artifacts SET status = 'ready', blob_id = $3, completed_at = $4,
            staging_cleanup_at = greatest(expires_at,$4) + INTERVAL '2 hours', row_version = row_version + 1
            WHERE id = $1 AND row_version = $2 AND status = 'pending' RETURNING {COLUMNS}");
        let row = sqlx::query(&sql)
            .bind(id)
            .bind(art.row_version)
            .bind(target)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(STALE)?;
        let ready = Artifact::decode(row)?;
        tx.commit().await?;
        Ok(ready)
    }
}

async fn lock(tx: &mut Transaction<'_, Postgres>, key: String) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn lock_blob_digest(
    tx: &mut Transaction<'_, Postgres>,
    sha256: &str,
) -> Result<(), sqlx::Error> {
    lock(tx, format!("artifact-blob:{sha256}")).await
}

pub(crate) async fn retire_release_blob(
    tx: &mut Transaction<'_, Postgres>,
    blob: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if let Some(id) = blob {
        if quarantine(tx, id).await? {
            schedule(tx, id, now + TimeDelta::hours(1)).await?;
        }
    }
    Ok(())
}

pub(crate) async fn schedule(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    available_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO gc_jobs (id, blob_id, status, attempt_count, available_at, row_version)
        VALUES ($1,$2,'pending',0,$3,1)
        ON CONFLICT (blob_id) WHERE status IN ('pending','processing') DO UPDATE
        SET available_at = EXCLUDED.available_at, row_version = gc_jobs.row_version + 1
        WHERE gc_jobs.status = 'pending' AND gc_jobs.available_at > EXCLUDED.available_at",
    )
    .bind(Uuid::new_v4())
    .bind(id)
    .bind(available_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(crate) async fn quarantine(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE blob_objects SET status = 'quarantined', row_version = row_version + 1
        WHERE id = $1 AND row_version = 1 AND status = 'pending'",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() == 1)
}
