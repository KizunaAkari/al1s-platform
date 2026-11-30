use std::sync::LazyLock;

use chrono::{DateTime, TimeDelta, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use uuid::Uuid;

use crate::notification::ApiError;
use crate::storage::{PresignedUpload, Storage};

mod bot_catalog;
mod verification;

pub(crate) const ARCHIVE_TYPE: &str = "application/x-tar";
pub(crate) const MAX_RANGE: i64 = 4 * 1024 * 1024;
const MAX_PACKAGE: i64 = 5 * 1024 * 1024 * 1024;

fn verified_qq_index(version: &str) -> Option<&'static str> {
    // Same reviewed image indexes as Python ops in components/qq_compatibility.py.
    match version {
        "8.1.9" => Some("sha256:5abd76aae928e46da490a48cf22dfe54dac4a19c4e334e6687bbc99fef1d17f0"),
        "8.3.2" => Some("sha256:0b9e20fdda15db223eceff87b0afd51c82dee156ce3c49424f1eb7f417786cdd"),
        _ => None,
    }
}
const NOT_FOUND: ApiError =
    ApiError::Missing("component_release_not_found", "Component Release not found");

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Component {
    Platform,
    Postgresql,
    S3,
    Mqtt,
    LinuxTerminal,
    QqBot,
    DiscordBot,
}

impl Component {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Platform => "platform",
            Self::Postgresql => "postgresql",
            Self::S3 => "s3",
            Self::Mqtt => "mqtt",
            Self::LinuxTerminal => "linux-terminal",
            Self::QqBot => "qq-bot",
            Self::DiscordBot => "discord-bot",
        }
    }

    fn accepts_repository(self, repository: &str) -> bool {
        match self {
            Self::Platform => repository == "al1s-platform",
            Self::Postgresql => matches!(
                repository,
                "postgres" | "m.daocloud.io/docker.io/library/postgres"
            ),
            Self::S3 => matches!(
                repository,
                "chrislusf/seaweedfs"
                    | "m.daocloud.io/docker.io/chrislusf/seaweedfs"
                    | "al1s-platform-storage"
            ),
            Self::Mqtt => matches!(
                repository,
                "eclipse-mosquitto" | "m.daocloud.io/docker.io/library/eclipse-mosquitto"
            ),
            Self::LinuxTerminal => matches!(repository, "al1s-terminal" | "al1s-terminal-next"),
            Self::QqBot | Self::DiscordBot => repository == "al1s-plachta",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Architecture {
    Amd64,
    Arm64,
}

impl Architecture {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Amd64 => "amd64",
            Self::Arm64 => "arm64",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum DataPolicy {
    #[default]
    SameFormat,
    Alembic,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Source {
    #[default]
    Archive,
    Registry,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseInput {
    pub(crate) release_id: Uuid,
    pub(crate) component: Component,
    version: String,
    pub(crate) architecture: Architecture,
    size_bytes: Option<i64>,
    sha256: Option<String>,
    pub(crate) candidate_image: Option<String>,
    expected_image_id: Option<String>,
    pub(crate) native_version: String,
    pub(crate) compatible_from: String,
    #[serde(default)]
    data_policy: DataPolicy,
    schema_from: Option<String>,
    schema_to: Option<String>,
    pub(crate) maa_version: Option<String>,
    #[serde(default)]
    source_kind: Source,
    registry_digest: Option<String>,
    platform_manifest_digest: Option<String>,
    runtime_artifact_digest: Option<String>,
    pub(crate) runtime_version: Option<String>,
    source_url: Option<String>,
    source_published_at: Option<DateTime<Utc>>,
    source_notes: Option<String>,
}

impl ReleaseInput {
    pub(crate) fn valid(&self) -> bool {
        static VERSION: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9._+-]{0,63}\z").unwrap());
        static TAG: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9._-]{0,127}\z").unwrap());
        static SOURCE_URL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\Ahttps://github\.com/LLOneBot/LuckyLilliaBot/releases/tag/v8\.[0-9]{1,4}\.[0-9]{1,4}\z").unwrap()
        });

        let hex = |value: &str| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        let length = |value: &Option<String>, maximum| {
            value
                .as_ref()
                .is_none_or(|value| value.chars().count() <= maximum)
        };
        if !VERSION.is_match(&self.version)
            || !VERSION.is_match(&self.native_version)
            || !(1..=128).contains(&self.compatible_from.chars().count())
            || !length(&self.candidate_image, 256)
            || !length(&self.schema_from, 64)
            || !length(&self.schema_to, 64)
            || !length(&self.maa_version, 64)
            || !length(&self.runtime_version, 64)
            || !length(&self.source_notes, 4000)
            || self
                .source_url
                .as_ref()
                .is_some_and(|url| !SOURCE_URL.is_match(url))
            || self
                .size_bytes
                .is_some_and(|size| !(1..=MAX_PACKAGE).contains(&size))
            || self.sha256.as_deref().is_some_and(|value| !hex(value))
            || [
                &self.expected_image_id,
                &self.registry_digest,
                &self.platform_manifest_digest,
                &self.runtime_artifact_digest,
            ]
            .into_iter()
            .flatten()
            .any(|value| !value.strip_prefix("sha256:").is_some_and(hex))
        {
            return false;
        }
        if self.source_kind == Source::Registry {
            if self.component != Component::QqBot
                || self.registry_digest.is_none()
                || self.platform_manifest_digest.is_none()
                || self.runtime_artifact_digest.is_none()
                || self.runtime_version.as_ref().is_none_or(String::is_empty)
                || self.size_bytes.is_some()
                || self.sha256.is_some()
                || self.data_policy != DataPolicy::SameFormat
                || self.schema_from.is_some()
                || self.schema_to.is_some()
                || self.maa_version.is_some()
                || self.candidate_image.is_some() != self.expected_image_id.is_some()
            {
                return false;
            }
            if self.candidate_image.is_none() {
                return true;
            }
        } else if self.size_bytes.is_none()
            || self.sha256.is_none()
            || self.expected_image_id.is_none()
        {
            return false;
        }

        self.candidate_image
            .as_deref()
            .and_then(|image| image.rsplit_once(':'))
            .is_some_and(|(repository, tag)| {
                self.component.accepts_repository(repository)
                    && TAG.is_match(tag)
                    && !matches!(tag, "latest" | "stable" | "rollback")
            })
            && (self.component != Component::LinuxTerminal
                || self.architecture == Architecture::Arm64)
            && (self.maa_version.is_none() || self.component == Component::LinuxTerminal)
            && (self.data_policy != DataPolicy::Alembic
                || (self.component == Component::Platform
                    && self
                        .schema_from
                        .as_ref()
                        .is_some_and(|value| !value.is_empty())
                    && self
                        .schema_to
                        .as_ref()
                        .is_some_and(|value| !value.is_empty())))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum State {
    Draft,
    Queued,
    Verifying,
    Published,
    Failed,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Release {
    #[serde(flatten)]
    pub(crate) input: ReleaseInput,
    state: State,
    row_version: i32,
    blob_id: Option<Uuid>,
    created_at: DateTime<Utc>,
    published_at: Option<DateTime<Utc>>,
    error_code: Option<String>,
    #[serde(skip_serializing)]
    lease_until: Option<DateTime<Utc>>,
}

impl Release {
    pub(crate) fn published(&self) -> bool {
        self.state == State::Published
    }

    pub(crate) fn into_wire(self) -> Value {
        serde_json::to_value(self).expect("serializable component release")
    }

    pub(crate) fn archive_identity(&self) -> Result<(i64, &str), ApiError> {
        self.input
            .size_bytes
            .zip(self.input.sha256.as_deref())
            .ok_or(ApiError::Incomplete)
    }
}

#[derive(Clone)]
pub(crate) struct Releases {
    pub(super) pool: PgPool,
    pub(super) storage: Storage,
}

impl Releases {
    pub(crate) async fn get(&self, identity: Uuid) -> Result<Release, ApiError> {
        self.find(identity).await?.ok_or(NOT_FOUND)
    }

    pub(crate) fn new(pool: PgPool, storage: Storage) -> Self {
        Self { pool, storage }
    }

    pub(crate) async fn list(
        &self,
        component: Component,
        limit: i64,
        cursor: Option<Uuid>,
    ) -> Result<Value, ApiError> {
        let anchor = match cursor {
            Some(identity) => Some(
                sqlx::query_scalar::<_, DateTime<Utc>>(
                    "SELECT created_at FROM component_releases WHERE id=$1 AND component=$2",
                )
                .bind(identity)
                .bind(component.name())
                .fetch_optional(&self.pool)
                .await?
                .ok_or(ApiError::Missing(
                    "component_release_cursor_not_found",
                    "Component Release Cursor not found",
                ))?,
            ),
            None => None,
        };
        let mut items = sqlx::query_scalar::<_, Json<Release>>(
            "SELECT to_jsonb(r)-'id'||jsonb_build_object('release_id',r.id)
             FROM component_releases r WHERE component=$1
             AND ($2::timestamptz IS NULL OR (created_at,id)<($2,$3))
             ORDER BY created_at DESC,id DESC LIMIT $4",
        )
        .bind(component.name())
        .bind(anchor)
        .bind(cursor)
        .bind(limit + 1)
        .fetch_all(&self.pool)
        .await?;
        let next_cursor = if items.len() > limit as usize {
            items.pop();
            items.last().map(|item| item.0.input.release_id)
        } else {
            None
        };
        let items: Vec<_> = items.into_iter().map(|item| item.0.into_wire()).collect();
        Ok(serde_json::json!({"items":items,"next_cursor":next_cursor}))
    }

    pub(crate) async fn create(&self, mut input: ReleaseInput) -> Result<Value, ApiError> {
        if input.source_kind != Source::Archive || input.component == Component::QqBot {
            return Err(ApiError::Invalid(
                "qq_candidates_managed",
                "QQ candidates come from the fixed official source",
            ));
        }
        input.source_published_at = input
            .source_published_at
            .and_then(|value| DateTime::from_timestamp_micros(value.timestamp_micros()));
        let inserted = sqlx::query_scalar::<_, Json<Release>>(
            "INSERT INTO component_releases AS r (
                id,component,version,architecture,size_bytes,sha256,candidate_image,
                expected_image_id,native_version,compatible_from,data_policy,schema_from,schema_to,
                maa_version,source_kind,registry_digest,platform_manifest_digest,
                runtime_artifact_digest,runtime_version,source_url,source_published_at,source_notes,
                state,created_at,row_version
             ) SELECT $2,component,version,architecture,size_bytes,sha256,candidate_image,
                expected_image_id,native_version,compatible_from,data_policy,schema_from,schema_to,
                maa_version,source_kind,registry_digest,platform_manifest_digest,
                runtime_artifact_digest,runtime_version,source_url,source_published_at,source_notes,
                'draft',now(),1
             FROM jsonb_populate_record(NULL::component_releases,$1)
             ON CONFLICT DO NOTHING RETURNING to_jsonb(r)-'id'||jsonb_build_object('release_id',r.id)",
        )
        .bind(Json(&input))
        .bind(input.release_id)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(Json(release)) = inserted {
            return Ok(release.into_wire());
        }
        if let Some(previous) = self.find(input.release_id).await? {
            if previous.input == input {
                return Ok(previous.into_wire());
            }
        }
        Err(ApiError::Conflict(
            "component_release_conflict",
            "Release identity or version exists",
        ))
    }

    pub(crate) async fn upload(&self, identity: Uuid) -> Result<PresignedUpload, ApiError> {
        let release = self.find(identity).await?.ok_or(NOT_FOUND)?;
        let Some(sha) = release
            .input
            .sha256
            .as_deref()
            .filter(|_| release.input.source_kind == Source::Archive)
        else {
            return Err(ApiError::Invalid(
                "candidate_has_no_archive",
                "This candidate is prepared by the registered builder",
            ));
        };
        if !matches!(release.state, State::Draft | State::Failed) {
            return Err(ApiError::Conflict(
                "component_upload_closed",
                "Version upload is closed",
            ));
        }
        self.storage
            .presign_upload(
                &staging_key(identity),
                ARCHIVE_TYPE,
                sha,
                TimeDelta::hours(1),
            )
            .await
            .map_err(|_| ApiError::Incomplete)
    }

    pub(crate) async fn publish(&self, identity: Uuid, expected: i32) -> Result<Value, ApiError> {
        let mut tx = self.pool.begin().await?;
        let release = lock(&mut tx, identity).await?.ok_or(NOT_FOUND)?;
        let result = match release.state {
            State::Queued | State::Verifying | State::Published => release,
            _ if release.row_version != expected => {
                return Err(ApiError::Conflict(
                    "component_release_changed",
                    "Refresh the version before publishing",
                ));
            }
            _ => {
                sqlx::query_scalar::<_, Json<Release>>(
                    "UPDATE component_releases AS r
                 SET state='queued',error_code=NULL,row_version=row_version+1
                 WHERE id=$1 RETURNING to_jsonb(r)-'id'||jsonb_build_object('release_id',r.id)",
                )
                .bind(identity)
                .fetch_one(&mut *tx)
                .await?
                .0
            }
        };
        tx.commit().await?;
        Ok(result.into_wire())
    }

    async fn find(&self, identity: Uuid) -> Result<Option<Release>, sqlx::Error> {
        Ok(sqlx::query_scalar::<_, Json<Release>>(
            "SELECT to_jsonb(r)-'id'||jsonb_build_object('release_id',r.id)
             FROM component_releases r WHERE id=$1",
        )
        .bind(identity)
        .fetch_optional(&self.pool)
        .await?
        .map(|row| row.0))
    }

    pub(crate) async fn host_release(
        &self,
        identity: Uuid,
        needs_object: bool,
    ) -> Result<(Release, Option<String>), ApiError> {
        let (Json(release), key) = sqlx::query_as::<_, (Json<Release>, Option<String>)>(
            "SELECT to_jsonb(r)-'id'||jsonb_build_object('release_id',r.id),b.object_key FROM component_releases r
             LEFT JOIN blob_objects b ON b.id=r.blob_id WHERE r.id=$1",
        )
        .bind(identity)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(NOT_FOUND)?;
        match release.state {
            State::Published => {}
            State::Verifying => {
                if release.lease_until.is_none_or(|until| until <= Utc::now()) {
                    return Err(ApiError::Conflict(
                        "component_verification_expired",
                        "Verification lease expired",
                    ));
                }
            }
            _ => {
                return Err(ApiError::Conflict(
                    "component_version_unpublished",
                    "Version is not published",
                ));
            }
        }
        if needs_object || release.input.source_kind == Source::Archive {
            if release.blob_id.is_none() {
                return Err(ApiError::Conflict(
                    "component_version_missing",
                    "Version blob is unavailable",
                ));
            }
            if key.is_none() {
                return Err(ApiError::Conflict(
                    "component_version_unavailable",
                    "Version object is not ready",
                ));
            }
        }
        Ok((release, key))
    }
}

async fn lock(
    tx: &mut Transaction<'_, Postgres>,
    identity: Uuid,
) -> Result<Option<Release>, sqlx::Error> {
    Ok(sqlx::query_scalar::<_, Json<Release>>(
        "SELECT to_jsonb(r)-'id'||jsonb_build_object('release_id',r.id)
         FROM component_releases r WHERE id=$1 FOR UPDATE",
    )
    .bind(identity)
    .fetch_optional(&mut **tx)
    .await?
    .map(|row| row.0))
}

fn staging_key(identity: Uuid) -> String {
    format!("component-release-uploads/{identity}")
}
