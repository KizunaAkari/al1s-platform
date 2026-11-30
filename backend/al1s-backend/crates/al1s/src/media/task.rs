use std::io;

use chrono::{TimeDelta, Utc};
use futures_util::{Stream, stream};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::storage::Storage;
use crate::terminal_blobs::RANGE_LIMIT;

pub(super) mod diagnostics;
pub(crate) use diagnostics::quick_failure_detail;
mod review;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/task_media_transfer.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/task_media_postgres.rs"]
mod postgres_tests;

pub(crate) const CHUNK: i64 = RANGE_LIMIT as i64;
const RECORDING_MISSING: Error =
    Error::Missing("task_recording_not_found", "Task Recording not found");

#[derive(Debug)]
pub(crate) enum Error {
    Missing(&'static str, &'static str),
    Invalid(&'static str, &'static str),
    Conflict(&'static str, &'static str),
    Database(sqlx::Error),
    Transfer,
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct File {
    pub file_name: String,
    pub sha256: String,
    pub size_bytes: i64,
    object_key: String,
}

#[derive(Clone, Copy)]
pub(crate) enum Source {
    Recording {
        task: Uuid,
        artifact: Uuid,
    },
    Screenshot {
        task: Uuid,
        attempt: Uuid,
        artifact: Uuid,
        preview: bool,
    },
    QuickTest {
        session: Uuid,
        artifact: Uuid,
    },
}

struct Transfer {
    next: i64,
    size: i64,
    digest: Option<Sha256>,
}

impl Transfer {
    fn bounds(&self) -> Option<(i64, i64)> {
        (self.next < self.size).then(|| {
            (
                self.next,
                self.next.saturating_add(CHUNK).min(self.size) - 1,
            )
        })
    }
    fn accept(&mut self, end: i64, bytes: &[u8], expected: &str) -> Result<(), Error> {
        if bytes.len() as i64 != end - self.next + 1 {
            return Err(Error::Transfer);
        }
        self.next = end + 1;
        if let Some(digest) = &mut self.digest {
            digest.update(bytes);
        }
        if self.next == self.size {
            self.finish(expected)?;
        }
        Ok(())
    }
    fn finish(&mut self, expected: &str) -> Result<(), Error> {
        if self.next != self.size
            || self
                .digest
                .take()
                .is_some_and(|digest| format!("{:x}", digest.finalize()) != expected)
        {
            return Err(Error::Transfer);
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    pool: PgPool,
    storage: Storage,
}

#[derive(Serialize)]
struct Recording {
    artifact_id: Uuid,
    attempt_id: Uuid,
    file_name: String,
    status: String,
    downloadable: bool,
}

#[derive(Serialize)]
pub(crate) struct Page {
    items: Vec<Recording>,
    next_cursor: Option<Uuid>,
}

type RecordingRow = (Uuid, Uuid, String, String, bool);

fn recording_page(rows: Vec<RecordingRow>, limit: u8) -> Page {
    let more = rows.len() > usize::from(limit);
    let items = rows
        .into_iter()
        .take(usize::from(limit))
        .map(
            |(artifact_id, attempt_id, file_name, status, downloadable)| Recording {
                artifact_id,
                attempt_id,
                file_name,
                status,
                downloadable,
            },
        )
        .collect::<Vec<_>>();
    let next_cursor = items.last().filter(|_| more).map(|item| item.artifact_id);
    Page { items, next_cursor }
}

impl Store {
    pub(crate) fn new(pool: PgPool, storage: Storage) -> Self {
        Self { pool, storage }
    }

    pub(crate) async fn recordings(
        &self,
        task: Uuid,
        cursor: Option<Uuid>,
        limit: u8,
    ) -> Result<Page, Error> {
        let rows=sqlx::query_as::<_,RecordingRow>(
            "SELECT a.id,a.owner_id,a.file_name,a.status,
                 coalesce(a.status='ready' AND b.status='ready' AND b.media_type='video/mp4'
                    AND r.status IN ('ended','cancelled','timed_out') AND r.ended_at>$3,false)
             FROM terminal_artifacts a JOIN execution_attempts r ON r.id=a.owner_id
             JOIN executions e ON e.id=r.execution_id JOIN task_requests t ON t.id=e.task_request_id
             LEFT JOIN blob_objects b ON b.id=a.blob_id
             WHERE t.id=$1 AND t.deleted_at IS NULL AND t.record_video AND a.owner_kind='formal_attempt'
               AND a.artifact_kind='video' AND ($2::uuid IS NULL OR a.id>$2)
             ORDER BY a.id LIMIT $4",
        ).bind(task).bind(cursor).bind(Utc::now()-TimeDelta::days(30))
            .bind(i64::from(limit)+1).fetch_all(&self.pool).await?;
        Ok(recording_page(rows, limit))
    }

    pub(crate) async fn quick_test_images(
        &self,
        session: Uuid,
        cursor: Option<Uuid>,
        limit: u8,
    ) -> Result<Page, Error> {
        let rows=sqlx::query_as::<_,RecordingRow>(
            "SELECT a.id,s.id,a.file_name,a.status,coalesce(a.status='ready' AND b.status='ready',false)
             FROM maa_quick_test_sessions s JOIN terminal_artifacts a ON a.owner_id=s.id AND a.terminal_id=s.terminal_id
             LEFT JOIN blob_objects b ON b.id=a.blob_id
             WHERE s.id=$1 AND s.status='completed' AND s.completed_at>$3 AND a.owner_kind='quick_test'
               AND a.artifact_kind='screenshot' AND ($2::uuid IS NULL OR a.id>$2)
             ORDER BY a.id LIMIT $4",
        ).bind(session).bind(cursor).bind(Utc::now()-TimeDelta::hours(24)).bind(i64::from(limit)+1)
            .fetch_all(&self.pool).await?;
        Ok(recording_page(rows, limit))
    }

    pub(crate) async fn metadata(&self, source: Source) -> Result<File, Error> {
        match source {
            Source::Recording { task, artifact } => self.recording(task, artifact).await,
            Source::Screenshot {
                task,
                attempt,
                artifact,
                ..
            } => self.screenshot(task, attempt, artifact).await,
            Source::QuickTest { session, artifact } => {
                self.quick_test_image(session, artifact).await
            }
        }
    }

    async fn quick_test_image(&self, session: Uuid, artifact: Uuid) -> Result<File, Error> {
        let found = sqlx::query_as::<_, (String, String, i64, String)>(
            "SELECT a.file_name,b.sha256,b.size_bytes,b.object_key FROM maa_quick_test_sessions s
             JOIN terminal_artifacts a ON a.owner_id=s.id AND a.terminal_id=s.terminal_id
             JOIN blob_objects b ON b.id=a.blob_id AND b.status='ready'
             WHERE s.id=$1 AND a.id=$2 AND s.status='completed' AND s.completed_at>$3
               AND a.owner_kind='quick_test' AND a.artifact_kind='screenshot' AND a.status='ready'",
        )
        .bind(session)
        .bind(artifact)
        .bind(Utc::now() - TimeDelta::hours(24))
        .fetch_optional(&self.pool)
        .await?
        .ok_or(RECORDING_MISSING)?;
        Ok(file(found))
    }

    async fn recording(&self, task: Uuid, artifact: Uuid) -> Result<File, Error> {
        let found = sqlx::query_as::<_, (String, String, i64, String)>(
            "SELECT a.file_name,b.sha256,b.size_bytes,b.object_key FROM terminal_artifacts a
             JOIN execution_attempts r ON r.id=a.owner_id JOIN executions e ON e.id=r.execution_id
             JOIN task_requests t ON t.id=e.task_request_id JOIN blob_objects b ON b.id=a.blob_id
             WHERE t.id=$1 AND t.deleted_at IS NULL AND t.record_video AND a.id=$2
               AND a.owner_kind='formal_attempt' AND a.artifact_kind='video' AND a.status='ready'
               AND b.status='ready' AND b.media_type='video/mp4'
               AND r.status IN ('ended','cancelled','timed_out') AND r.ended_at>$3",
        )
        .bind(task)
        .bind(artifact)
        .bind(Utc::now() - TimeDelta::days(30))
        .fetch_optional(&self.pool)
        .await?
        .ok_or(RECORDING_MISSING)?;
        Ok(file(found))
    }

    pub(crate) async fn range(
        &self,
        source: Source,
        start: i64,
        end: i64,
    ) -> Result<(File, Vec<u8>), Error> {
        let item = self.metadata(source).await?;
        if start < 0 || end < start || end >= item.size_bytes {
            return Err(Error::Invalid(
                "invalid_recording_range",
                "Invalid recording byte range",
            ));
        }
        if end - start >= CHUNK {
            return Err(Error::Invalid(
                "recording_range_too_large",
                "Maximum range is 4 MiB",
            ));
        }
        let bytes = self
            .storage
            .get_range(&item.object_key, start, end)
            .await
            .map_err(|_| Error::Transfer)?;
        Ok((item, bytes))
    }

    pub(crate) fn stream(
        &self,
        source: Source,
        expected: File,
    ) -> impl Stream<Item = Result<Vec<u8>, io::Error>> + use<> {
        let transfer = Transfer {
            next: 0,
            size: expected.size_bytes,
            digest: matches!(source, Source::Screenshot { .. }).then(Sha256::new),
        };
        stream::try_unfold(
            (self.clone(), source, expected, transfer),
            |(store, source, expected, mut transfer)| async move {
                let read = async {
                    let Some((start, end)) = transfer.bounds() else {
                        transfer.finish(&expected.sha256)?;
                        if let Source::Screenshot {
                            task,
                            attempt,
                            artifact,
                            preview: false,
                        } = source
                        {
                            store.downloaded(task, attempt, artifact, &expected).await?;
                        }
                        return Ok(None);
                    };
                    let current = store.metadata(source).await?;
                    if current != expected {
                        return Err(Error::Transfer);
                    }
                    let bytes = store
                        .storage
                        .get_range(&expected.object_key, start, end)
                        .await
                        .map_err(|_| Error::Transfer)?;
                    transfer.accept(end, &bytes, &expected.sha256)?;
                    Ok(Some((bytes, (store, source, expected, transfer))))
                }
                .await;
                read.map_err(|_: Error| io::Error::other("task media transfer stopped"))
            },
        )
    }
}

fn file((file_name, sha256, size_bytes, object_key): (String, String, i64, String)) -> File {
    File {
        file_name,
        sha256,
        size_bytes,
        object_key,
    }
}
