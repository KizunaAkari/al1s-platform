use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{Row, types::Json};
use uuid::Uuid;

use super::{CHANGED, Error, Store, UNKNOWN, event, lock_authenticated};

#[derive(Deserialize)]
pub(crate) struct PublishCapability {
    pub revision: i32,
    #[serde(flatten)]
    pub manifest: CapabilityManifest,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CapabilityManifest {
    schema_version: i32,
    protocol_version: i32,
    agent_version: String,
    os_name: String,
    os_version: String,
    architecture: String,
    cpu_cores: i32,
    memory_bytes: i64,
    storage_available_bytes: i64,
    accelerator_type: Option<String>,
    #[serde(default)]
    low_resource: bool,
    #[serde(default)]
    provider_keys: Vec<String>,
    #[serde(default)]
    details: Map<String, Value>,
}

impl CapabilityManifest {
    pub(crate) fn valid(&self) -> bool {
        self.schema_version > 0
            && self.protocol_version > 0
            && (1..=4096).contains(&self.cpu_cores)
            && self.memory_bytes >= 0
            && self.storage_available_bytes >= 0
            && [
                (&self.agent_version, 64),
                (&self.os_name, 64),
                (&self.os_version, 128),
                (&self.architecture, 64),
            ]
            .into_iter()
            .all(|(value, max)| (1..=max).contains(&value.chars().count()))
            && self
                .accelerator_type
                .as_ref()
                .is_none_or(|value| value.chars().count() <= 64)
            && self.provider_keys.len() <= 128
    }

    fn hash(&self) -> String {
        let mut payload = serde_json::to_value(self).expect("terminal manifest serializes");
        let mut keys = self.provider_keys.iter().collect::<Vec<_>>();
        keys.sort_unstable();
        payload["provider_keys"] = json!(keys);
        al1s_maa::manifest_hash(&payload)
    }
}

#[derive(Serialize)]
pub(crate) struct Published {
    profile_id: Uuid,
    terminal_id: Uuid,
    revision: i32,
    manifest_hash: String,
    created_at: DateTime<Utc>,
}

#[derive(Serialize)]
pub(crate) struct Detail {
    profile_id: Uuid,
    revision: i32,
    observed_at: DateTime<Utc>,
    os_name: String,
    architecture: String,
    cpu_cores: i32,
    memory_bytes: i64,
    storage_available_bytes: i64,
    provider_keys: Vec<String>,
    adb_online: i64,
    adb_offline: i64,
    adb_unauthorized: i64,
}

impl Store {
    pub(crate) async fn publish(
        &self,
        id: Uuid,
        authorization: &str,
        input: PublishCapability,
        correlation: Uuid,
    ) -> Result<Published, Error> {
        let digest = self.verify_credential(id, authorization).await?;
        let mut tx = self.pool.begin().await?;
        let terminal = lock_authenticated(&mut tx, id, &digest).await?;
        let PublishCapability { revision, manifest } = input;
        let manifest_hash = manifest.hash();
        if let Some((profile_id, stored_hash, created_at)) =
            sqlx::query_as::<_, (Uuid, String, DateTime<Utc>)>(
                "SELECT id,manifest_hash,created_at FROM terminal_capability_profiles
             WHERE terminal_id=$1 AND revision=$2",
            )
            .bind(id)
            .bind(revision)
            .fetch_optional(&mut *tx)
            .await?
        {
            let differs = stored_hash != manifest_hash;
            tx.commit().await?;
            if differs {
                return Err(Error::Conflict(
                    "capability_revision_conflict",
                    "Capability revision already exists with different content",
                ));
            }
            return Ok(Published {
                profile_id,
                terminal_id: id,
                revision,
                manifest_hash,
                created_at,
            });
        }
        if let Some(current) = terminal.current_capability_profile_id {
            let stored = sqlx::query_scalar::<_, i32>(
                "SELECT revision FROM terminal_capability_profiles WHERE id=$1",
            )
            .bind(current)
            .fetch_optional(&mut *tx)
            .await?;
            if stored.is_some_and(|value| value >= revision) {
                return Err(Error::Conflict(
                    "stale_capability_revision",
                    "Capability revision must increase monotonically",
                ));
            }
        }
        let profile_id = Uuid::new_v4();
        let created_at = sqlx::query_scalar::<_,DateTime<Utc>>(
            "INSERT INTO terminal_capability_profiles (id,terminal_id,revision,schema_version,protocol_version,
               agent_version,os_name,os_version,architecture,cpu_cores,memory_bytes,storage_available_bytes,
               accelerator_type,low_resource,provider_keys,details,manifest_hash)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)
             RETURNING created_at",
        ).bind(profile_id).bind(id).bind(revision).bind(manifest.schema_version)
            .bind(manifest.protocol_version).bind(&manifest.agent_version).bind(manifest.os_name)
            .bind(manifest.os_version).bind(manifest.architecture).bind(manifest.cpu_cores)
            .bind(manifest.memory_bytes).bind(manifest.storage_available_bytes).bind(manifest.accelerator_type)
            .bind(manifest.low_resource).bind(Json(manifest.provider_keys)).bind(Json(manifest.details))
            .bind(&manifest_hash).fetch_one(&mut *tx).await?;
        let changed = sqlx::query(
            "UPDATE terminals SET current_capability_profile_id=$3,agent_version=$4,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL",
        ).bind(id).bind(terminal.row_version).bind(profile_id).bind(manifest.agent_version)
            .execute(&mut *tx).await?;
        if changed.rows_affected() != 1 {
            return Err(CHANGED);
        }
        event(&mut tx, ("terminal.capabilities_changed.v1","terminal.capability.publish"), ("terminal",id),
            ("terminal",Some(id)), correlation, Utc::now(),
            json!({"terminal_id":id,"profile_id":profile_id,"revision":revision,"manifest_hash":manifest_hash}),
        ).await?;
        tx.commit().await?;
        Ok(Published {
            profile_id,
            terminal_id: id,
            revision,
            manifest_hash,
            created_at,
        })
    }

    pub(crate) async fn capability(&self, id: Uuid) -> Result<Option<Detail>, Error> {
        let row = sqlx::query(
            "SELECT t.current_capability_profile_id, p.id, p.revision, p.created_at, p.os_name,
                p.architecture,p.cpu_cores,p.memory_bytes,p.storage_available_bytes,p.provider_keys,p.details
             FROM terminals t LEFT JOIN terminal_capability_profiles p
                ON p.id=t.current_capability_profile_id AND p.terminal_id=t.id
             WHERE t.id=$1 AND t.deleted_at IS NULL",
        ).bind(id).fetch_optional(&self.pool).await?.ok_or(UNKNOWN)?;
        if row
            .try_get::<Option<Uuid>, _>("current_capability_profile_id")?
            .is_none()
        {
            return Ok(None);
        }
        let profile_id = row
            .try_get::<Option<Uuid>, _>("id")?
            .ok_or(Error::Conflict(
                "capability_unavailable",
                "Capability profile unavailable",
            ))?;
        let details = row.try_get::<Value, _>("details")?;
        let count = |key: &str| {
            details["adb"][key]
                .as_i64()
                .filter(|count| (0..=10000).contains(count))
                .unwrap_or_default()
        };
        Ok(Some(Detail {
            profile_id,
            revision: row.try_get("revision")?,
            observed_at: row.try_get("created_at")?,
            os_name: row.try_get("os_name")?,
            architecture: row.try_get("architecture")?,
            cpu_cores: row.try_get("cpu_cores")?,
            memory_bytes: row.try_get("memory_bytes")?,
            storage_available_bytes: row.try_get("storage_available_bytes")?,
            provider_keys: row.try_get::<Json<Vec<String>>, _>("provider_keys")?.0,
            adb_online: count("online_devices"),
            adb_offline: count("offline_devices"),
            adb_unauthorized: count("unauthorized_devices"),
        }))
    }
}

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/terminal_capability.rs"]
mod terminal_capability_tests;
