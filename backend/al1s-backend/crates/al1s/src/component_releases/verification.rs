use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::json;
use sqlx::{Postgres, Transaction, types::Json};
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use uuid::Uuid;

use super::{
    ARCHIVE_TYPE, Component, Release, Releases, Source, State, lock, staging_key, verified_qq_index,
};
use crate::artifacts::{lock_blob_digest, retire_release_blob};
use crate::inventory::InventoryHost;
use crate::retained_logs::{Level, LocalLog};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/component_releases.rs"]
mod tests;

const LEASE: TimeDelta = TimeDelta::minutes(30);
const ARCHIVE_FAILED: &str = "component_package_verification_failed";
const REGISTRY_FAILED: &str = "qq_candidate_preparation_failed";

struct Job {
    release: Release,
    destination: Option<String>,
}

enum ResultProof {
    Archive,
    Registry(BuiltQqCandidate),
    Failed(&'static str),
}

#[derive(Deserialize)]
struct NativeProbe {
    generation: i32,
    state: String,
    native_version: Option<String>,
}

#[derive(Deserialize)]
struct RegistryProbe {
    state: String,
    result: Option<BuiltQqCandidate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuiltQqCandidate {
    candidate_image: String,
    expected_image_id: String,
    role: String,
    native_version: String,
    runtime_version: String,
    proof: bool,
}

impl BuiltQqCandidate {
    fn matches(&self, release: &Release) -> bool {
        let input = &release.input;
        if !self.proof
            || self.role != "qq"
            || input.component != Component::QqBot
            || Some(self.runtime_version.as_str()) != input.runtime_version.as_deref()
            || self.native_version != input.native_version
            || verified_qq_index(&input.native_version).is_none()
            || verified_qq_index(&input.native_version) != input.registry_digest.as_deref()
            || input.compatible_from
                != super::bot_catalog::reviewed_compatibility(&input.native_version)
        {
            return false;
        }
        let mut candidate = input.clone();
        candidate.candidate_image = Some(self.candidate_image.clone());
        candidate.expected_image_id = Some(self.expected_image_id.clone());
        candidate.valid()
    }
}

impl Releases {
    pub(crate) async fn run_verification(
        &self,
        linux: crate::linux_releases::LinuxReleases,
        host: Option<InventoryHost>,
        mut ready: watch::Receiver<bool>,
        mut shutdown: watch::Receiver<bool>,
        logs: mpsc::Sender<LocalLog>,
    ) {
        if !tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => false,
            ready = ready.wait_for(|start| *start) => ready.is_ok(),
        } {
            return;
        }
        let mut ticks = interval(Duration::from_secs(2));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => break,
                _ = ticks.tick() => {}
            }
            let completion = tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => break,
                result = linux.work_once() => result,
            };
            if completion.is_err() {
                worker_error(&logs);
            }
            let job = match self.claim(Utc::now()).await {
                Ok(Some(job)) => job,
                Ok(None) => continue,
                Err(_) => {
                    worker_error(&logs);
                    continue;
                }
            };
            let proof = tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => break,
                proof = self.verify(&job, host.as_ref()) => proof,
            };
            if self.finish(&job, proof, Utc::now()).await.is_err() {
                worker_error(&logs);
            }
        }
    }

    async fn claim(&self, now: DateTime<Utc>) -> Result<Option<Job>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let Some(Json(mut release)) = sqlx::query_scalar::<_, Json<Release>>(
            "SELECT to_jsonb(r)-'id'||jsonb_build_object('release_id',r.id) FROM component_releases r
             WHERE state='queued' OR (state='verifying' AND lease_until<=$1)
             ORDER BY created_at,id LIMIT 1 FOR UPDATE SKIP LOCKED",
        )
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        if release.state == State::Verifying {
            fail(&mut tx, &release, "component_verification_interrupted", now).await?;
            tx.commit().await?;
            return Ok(None);
        }
        let identity = release.input.release_id;
        let (blob, destination) = if release.input.source_kind == Source::Archive {
            let id = Uuid::new_v4();
            let key = format!("component-releases/{identity}/{id}");
            sqlx::query(
                "INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,row_version)
                 VALUES ($1,$2,$3,$4,$5,'pending',1)",
            ).bind(id)
             .bind(&release.input.sha256)
             .bind(release.input.size_bytes)
             .bind(ARCHIVE_TYPE)
             .bind(&key)
             .execute(&mut *tx)
             .await?;
            (Some(id), Some(key))
        } else {
            (None, None)
        };
        release.blob_id = blob;
        release.state = State::Verifying;
        release.lease_until = Some(now + LEASE);
        release.row_version = sqlx::query_scalar(
            "UPDATE component_releases SET blob_id=$2,state='verifying',lease_until=$3,
              row_version=row_version+1 WHERE id=$1 RETURNING row_version",
        )
        .bind(identity)
        .bind(blob)
        .bind(release.lease_until)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(Job {
            release,
            destination,
        }))
    }

    async fn verify(&self, job: &Job, host: Option<&InventoryHost>) -> ResultProof {
        let code = match job.release.input.source_kind {
            Source::Archive => ARCHIVE_FAILED,
            Source::Registry => REGISTRY_FAILED,
        };
        let Some(host) = host else {
            return ResultProof::Failed(code);
        };
        let remaining = job
            .release
            .lease_until
            .and_then(|until| (until - Utc::now()).to_std().ok())
            .unwrap_or_default();
        match timeout(remaining, self.probe_host(job, host)).await {
            Ok(Some(proof)) => proof,
            Ok(None) => ResultProof::Failed(code),
            Err(_) => ResultProof::Failed("component_verification_timeout"),
        }
    }

    async fn probe_host(&self, job: &Job, host: &InventoryHost) -> Option<ResultProof> {
        let release = &job.release;
        let identity = release.input.release_id;
        if let Some(destination) = &job.destination {
            let (size, sha) = release.archive_identity().ok()?;
            self.storage
                .finalize_artifact(&staging_key(identity), destination, size, sha, ARCHIVE_TYPE)
                .await
                .ok()?;
            // The Docker host rechecks the stream digest, Docker archive, and native image.
            let mut response: NativeProbe = host
                .request("verify-release", Some(json!({"release_id":identity})))
                .await?;
            let status = format!(
                "verifications/{identity}?generation={}",
                release.row_version
            );
            loop {
                if response.generation != release.row_version {
                    return None;
                }
                match response.state.as_str() {
                    "completed" => {
                        return (response.native_version.as_deref()
                            == Some(&release.input.native_version))
                        .then_some(ResultProof::Archive);
                    }
                    "accepted" | "running" => sleep(Duration::from_secs(1)).await,
                    _ => return None,
                }
                response = host.request(&status, None).await?;
            }
        }
        let mut response: RegistryProbe = host
            .request(
                "qq-candidates/prepare",
                Some(json!({"release_id":identity})),
            )
            .await?;
        let status = format!("qq-candidates/{identity}");
        loop {
            match response.state.as_str() {
                "completed" => {
                    return response
                        .result
                        .filter(|proof| proof.matches(release))
                        .map(ResultProof::Registry);
                }
                "preparing" => sleep(Duration::from_secs(2)).await,
                _ => return None,
            }
            response = host.request(&status, None).await?;
        }
    }

    async fn finish(
        &self,
        job: &Job,
        proof: ResultProof,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        let identity = job.release.input.release_id;
        let mut tx = self.pool.begin().await?;
        let Some(release) = lock(&mut tx, identity).await? else {
            return Ok(());
        };
        if release.state != State::Verifying || release.row_version != job.release.row_version {
            return Ok(());
        }
        if let ResultProof::Failed(code) = proof {
            fail(&mut tx, &release, code, now).await?;
        } else if release
            .lease_until
            .is_none_or(|until| until <= now.max(Utc::now()))
        {
            fail(&mut tx, &release, "component_verification_timeout", now).await?;
        } else {
            match proof {
                ResultProof::Archive if release.input.source_kind == Source::Archive => {
                    finish_archive(&mut tx, &release, now).await?;
                }
                ResultProof::Registry(proof)
                    if release.input.source_kind == Source::Registry && proof.matches(&release) =>
                {
                    sqlx::query(
                        "UPDATE component_releases SET state='published', published_at=$2, lease_until=NULL,
                         row_version=row_version+1,candidate_image=$3,expected_image_id=$4 WHERE id=$1",
                    )
                    .bind(identity).bind(now).bind(proof.candidate_image).bind(proof.expected_image_id)
                    .execute(&mut *tx).await?;
                }
                _ => {
                    fail(
                        &mut tx,
                        &release,
                        "component_verification_proof_invalid",
                        now,
                    )
                    .await?
                }
            }
        }
        tx.commit().await
    }
}

async fn finish_archive(
    tx: &mut Transaction<'_, Postgres>,
    release: &Release,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let (Ok((size, sha)), Some(blob)) = (release.archive_identity(), release.blob_id) else {
        return fail(tx, release, "component_blob_changed", now).await;
    };
    lock_blob_digest(tx, sha).await?;
    let ready = sqlx::query_as::<_, (Uuid, i64, String)>(
        "SELECT id,size_bytes,media_type FROM blob_objects WHERE sha256=$1 AND status='ready'",
    )
    .bind(sha)
    .fetch_optional(&mut **tx)
    .await?;
    let target = match ready {
        Some((_, ready_size, media)) if ready_size != size || media != ARCHIVE_TYPE => {
            return fail(tx, release, "component_blob_conflict", now).await;
        }
        Some((id, _, _)) => id,
        None => blob,
    };
    let promotable = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM blob_objects WHERE id=$1 AND status='pending' AND row_version=1 FOR UPDATE",
    )
    .bind(blob)
    .fetch_optional(&mut **tx)
    .await?;
    if promotable.is_none() {
        return fail(tx, release, "component_blob_changed", now).await;
    }
    if release.input.component == Component::LinuxTerminal
        && !mirror_linux(tx, release, target, now).await?
    {
        return fail(tx, release, "linux_release_version_conflict", now).await;
    }
    if target == blob {
        sqlx::query(
            "UPDATE blob_objects SET status='ready', ready_at=$2, row_version=row_version+1 WHERE id=$1",
        ).bind(blob).bind(now).execute(&mut **tx).await?;
    } else {
        retire_release_blob(tx, Some(blob), now).await?;
    }
    sqlx::query(
        "UPDATE component_releases SET state='published', published_at=$2,
         lease_until=NULL, row_version=row_version+1, blob_id=$3 WHERE id=$1",
    )
    .bind(release.input.release_id)
    .bind(now)
    .bind(target)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn mirror_linux(
    tx: &mut Transaction<'_, Postgres>,
    release: &Release,
    blob: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let input = &release.input;
    let created = sqlx::query(
        "INSERT INTO linux_releases (id,version,architecture,size_bytes,sha256,candidate_image,
          expected_image_id,state,created_at,published_at,blob_id,row_version)
         VALUES ($1,$2,'arm64',$3,$4,$5,$6,'published',$7,$8,$9,1) ON CONFLICT DO NOTHING",
    )
    .bind(input.release_id)
    .bind(&input.version)
    .bind(input.size_bytes)
    .bind(&input.sha256)
    .bind(&input.candidate_image)
    .bind(&input.expected_image_id)
    .bind(release.created_at)
    .bind(now)
    .bind(blob)
    .execute(&mut **tx)
    .await?;
    if created.rows_affected() == 1 {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM linux_releases
         WHERE id=$1 AND version=$2 AND architecture='arm64' AND sha256=$3 AND expected_image_id=$4)",
    ).bind(input.release_id).bind(&input.version).bind(&input.sha256).bind(&input.expected_image_id)
     .fetch_one(&mut **tx).await
}

async fn fail(
    tx: &mut Transaction<'_, Postgres>,
    release: &Release,
    code: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE component_releases SET state='failed', error_code=$2, blob_id=NULL,
         lease_until=NULL, row_version=row_version+1 WHERE id=$1",
    )
    .bind(release.input.release_id)
    .bind(code)
    .execute(&mut **tx)
    .await?;
    retire_release_blob(tx, release.blob_id, now).await
}

fn worker_error(logs: &mpsc::Sender<LocalLog>) {
    let _ = logs.try_send(LocalLog {
        occurred_at: Utc::now(),
        level: Level::Error,
        message: "component_release_verification_database_retry".to_owned(),
    });
}
