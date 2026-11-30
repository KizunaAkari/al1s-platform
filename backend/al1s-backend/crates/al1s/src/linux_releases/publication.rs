use super::*;
use crate::artifacts::{lock_blob_digest, retire_release_blob};

struct Job {
    id: Uuid,
    blob: Uuid,
    object_key: String,
    sha256: String,
    size: i64,
    version: i32,
}

impl LinuxReleases {
    pub(crate) async fn work_once(&self) -> Result<(), sqlx::Error> {
        if let Some(job) = self.claim(Utc::now()).await? {
            let verified = self
                .storage
                .finalize_artifact(
                    &staging_key(job.id),
                    &job.object_key,
                    job.size,
                    &job.sha256,
                    ARCHIVE_TYPE,
                )
                .await
                .is_ok();
            self.finish(&job, verified, Utc::now()).await?;
        }
        self.cleanup_once().await
    }

    async fn claim(&self, now: DateTime<Utc>) -> Result<Option<Job>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let Some(Json(row)) = sqlx::query_scalar::<_, Json<Release>>(&format!(
            "SELECT {RECORD} FROM linux_releases r
             WHERE state='queued' OR (state='verifying' AND lease_until<=$1)
             ORDER BY created_at,id LIMIT 1 FOR UPDATE SKIP LOCKED",
        ))
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        if row.state == State::Verifying {
            fail(&mut tx, &row, "verification_interrupted", now).await?;
            tx.commit().await?;
            return Ok(None);
        }
        let release = row.input;
        let blob = Uuid::new_v4();
        let object_key = format!("linux-releases/{}/{blob}", release.release_id);
        sqlx::query(
            "INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,row_version)
             VALUES ($1,$2,$3,$4,$5,'pending',1)",
        ).bind(blob).bind(&release.sha256).bind(release.size_bytes).bind(ARCHIVE_TYPE)
         .bind(&object_key).execute(&mut *tx).await?;
        let version = sqlx::query_scalar(
            "UPDATE linux_releases SET blob_id=$2,state='verifying',lease_until=$3,row_version=row_version+1
             WHERE id=$1 RETURNING row_version",
        ).bind(release.release_id).bind(blob).bind(now+TimeDelta::minutes(30)).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(Some(Job {
            id: release.release_id,
            blob,
            object_key,
            sha256: release.sha256,
            size: release.size_bytes,
            version,
        }))
    }

    async fn finish(
        &self,
        job: &Job,
        verified: bool,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = lock(&mut tx, job.id).await? else {
            return Ok(());
        };
        if row.state != State::Verifying
            || row.row_version != job.version
            || row.blob_id != Some(job.blob)
        {
            return Ok(());
        }
        if !verified {
            fail(&mut tx, &row, "release_verification_failed", now).await?;
        } else if row.lease_until.is_none_or(|until| until <= now) {
            fail(&mut tx, &row, "verification_timeout", now).await?;
        } else {
            promote(&mut tx, &row, job, now).await?;
        }
        tx.commit().await
    }

    async fn cleanup_once(&self) -> Result<(), sqlx::Error> {
        let Some((id, lease)) = sqlx::query_as::<_, (Uuid, DateTime<Utc>)>(
            "WITH due AS (
                SELECT id FROM linux_releases
                WHERE state='published' AND staging_cleanup_at<=now()
                ORDER BY staging_cleanup_at,id LIMIT 1 FOR UPDATE SKIP LOCKED
             )
             UPDATE linux_releases r SET staging_cleanup_at=now()+interval '15 minutes'
             FROM due WHERE r.id=due.id RETURNING r.id,r.staging_cleanup_at",
        )
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(());
        };
        if self.storage.delete(&staging_key(id)).await.is_ok() {
            sqlx::query(
                "UPDATE linux_releases SET staging_cleanup_at=now()+interval '1 day'
                 WHERE id=$1 AND state='published' AND staging_cleanup_at=$2",
            )
            .bind(id)
            .bind(lease)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }
}

async fn promote(
    tx: &mut Transaction<'_, Postgres>,
    row: &Release,
    job: &Job,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    lock_blob_digest(tx, &job.sha256).await?;
    let existing = sqlx::query_as::<_, (Uuid, i64, String)>(
        "SELECT id,size_bytes,media_type FROM blob_objects WHERE sha256=$1 AND status='ready'",
    )
    .bind(&job.sha256)
    .fetch_optional(&mut **tx)
    .await?;
    let blob = if let Some((ready, size, media)) = existing {
        if size != job.size || media != ARCHIVE_TYPE {
            return fail(tx, row, "release_blob_conflict", now).await;
        }
        ready
    } else {
        let promoted = sqlx::query(
            "UPDATE blob_objects SET status='ready',ready_at=$2,row_version=row_version+1
             WHERE id=$1 AND row_version=1 AND status='pending'",
        )
        .bind(job.blob)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        if promoted.rows_affected() != 1 {
            return fail(tx, row, "release_blob_changed", now).await;
        }
        job.blob
    };
    let Json(published) = sqlx::query_scalar::<_, Json<Release>>(&format!(
        "UPDATE linux_releases AS r SET state='published',blob_id=$2,published_at=$3,lease_until=NULL,
            staging_cleanup_at=$4,row_version=row_version+1 WHERE id=$1 RETURNING {RECORD}",
    )).bind(job.id).bind(blob).bind(now).bind(now+TimeDelta::hours(2)).fetch_one(&mut **tx).await?;
    if blob != job.blob {
        retire_release_blob(tx, Some(job.blob), now).await?;
    }
    audit(tx, &published).await
}

async fn fail(
    tx: &mut Transaction<'_, Postgres>,
    row: &Release,
    error: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let Json(failed) = sqlx::query_scalar::<_, Json<Release>>(&format!(
        "UPDATE linux_releases AS r SET state='failed',error_code=$2,blob_id=NULL,lease_until=NULL,
            row_version=row_version+1 WHERE id=$1 RETURNING {RECORD}",
    ))
    .bind(row.input.release_id)
    .bind(error)
    .fetch_one(&mut **tx)
    .await?;
    retire_release_blob(tx, row.blob_id, now).await?;
    audit(tx, &failed).await
}
