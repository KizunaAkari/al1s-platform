use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow, types::Json};
use uuid::Uuid;

use super::{Device, Error, Mode, Store, TERMINAL_MISSING, event, insert, locked, update_mode};

const IDENTIFIER_MISSING: Error = Error::Missing(
    "target_device_identifier_not_found",
    "Target Device Identifier not found",
);
const IDENTIFIER_CHANGED: Error = Error::Conflict(
    "stale_device_identifier",
    "Device identifier changed concurrently",
);
const UNAUTHORIZED: Error = Error::Authentication(
    "invalid_terminal_credential",
    "Terminal credential is invalid",
);

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Source {
    ApkInstallation,
    AdbSerial,
    AndroidId,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::ApkInstallation => "apk_installation",
            Self::AdbSerial => "adb_serial",
            Self::AndroidId => "android_id",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Discover {
    source_type: Source,
    pub identifier: String,
    adb_state: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum AdbState {
    Device,
    Offline,
    Unauthorized,
    Other,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct AdbObservation {
    identifier_id: Uuid,
    adb_state: AdbState,
}

#[derive(Serialize)]
pub(crate) struct Identifier {
    identifier_id: Uuid,
    target_device_id: Option<Uuid>,
    source_terminal_id: Uuid,
    source_type: String,
    display_hint: String,
    row_version: i32,
    created_at: DateTime<Utc>,
    bound_at: Option<DateTime<Utc>>,
    adb_state: Option<String>,
    observed_at: Option<DateTime<Utc>>,
}

impl Identifier {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            identifier_id: row.try_get("id")?,
            target_device_id: row.try_get("target_device_id")?,
            source_terminal_id: row.try_get("source_terminal_id")?,
            source_type: row.try_get("source_type")?,
            display_hint: row.try_get("display_hint")?,
            row_version: row.try_get("row_version")?,
            created_at: row.try_get("created_at")?,
            bound_at: row.try_get("bound_at")?,
            adb_state: row.try_get("adb_state")?,
            observed_at: row.try_get("observed_at")?,
        })
    }
}

#[derive(Serialize)]
pub(crate) struct DiscoveryPage {
    items: Vec<Identifier>,
    next_cursor: Option<Uuid>,
}

impl Store {
    pub(crate) async fn discoveries(
        &self,
        terminal: Uuid,
        after: Option<Uuid>,
        limit: u8,
    ) -> Result<DiscoveryPage, Error> {
        let mut tx = self.pool.begin().await?;
        let active = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM terminals WHERE id=$1 AND deleted_at IS NULL)",
        )
        .bind(terminal)
        .fetch_one(&mut *tx)
        .await?;
        if !active {
            return Err(TERMINAL_MISSING);
        }
        let rows=sqlx::query(
            "SELECT * FROM target_device_identifiers WHERE source_terminal_id=$1 AND source_type='adb_serial'
              AND deleted_at IS NULL AND ($2::uuid IS NULL OR id>$2)
             ORDER BY id LIMIT $3",
        ).bind(terminal).bind(after).bind(i64::from(limit)).fetch_all(&mut *tx).await?;
        let items = rows
            .iter()
            .map(Identifier::from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = items
            .last()
            .filter(|_| items.len() == usize::from(limit))
            .map(|item| item.identifier_id);
        tx.commit().await?;
        Ok(DiscoveryPage { items, next_cursor })
    }

    pub(crate) async fn discover(
        &self,
        authorization: &str,
        input: Discover,
        correlation: Uuid,
    ) -> Result<Identifier, Error> {
        if crate::credentials::bearer(authorization).is_none() {
            return Err(UNAUTHORIZED);
        }
        let source = input.source_type.name();
        let (digest, hint) = protected_identifier(source, &input.identifier)?;
        if input.adb_state.as_deref().is_some_and(|value| {
            input.source_type != Source::AdbSerial
                || !matches!(value, "device" | "offline" | "unauthorized" | "other")
        }) {
            return Err(Error::Invalid("invalid_adb_state", "ADB state is invalid"));
        }
        let now = Utc::now();
        let terminal = crate::credentials::authenticated_identity(&self.pool, authorization)
            .await?
            .ok_or(UNAUTHORIZED)?
            .terminal_id;
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT * FROM target_device_identifiers
             WHERE source_type=$1 AND identifier_digest=$2 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(source)
        .bind(&digest)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = row {
            let current = Identifier::from_row(&row)?;
            if current.source_terminal_id != terminal {
                return Err(Error::Conflict(
                    "device_identifier_source_conflict",
                    "Device identifier was already reported by another terminal",
                ));
            }
            let result = if let Some(state) = input
                .adb_state
                .as_deref()
                .filter(|_| current.observed_at.is_none_or(|time| time <= now))
            {
                let row = sqlx::query(
                    "UPDATE target_device_identifiers SET adb_state=$2,observed_at=$3
                     WHERE id=$1 RETURNING *",
                )
                .bind(current.identifier_id)
                .bind(state)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?;
                Identifier::from_row(&row)?
            } else {
                current
            };
            tx.commit().await?;
            return Ok(result);
        }
        let row=sqlx::query(
            "INSERT INTO target_device_identifiers (id,source_terminal_id,source_type,identifier_digest,
               display_hint,row_version,adb_state,observed_at)
             VALUES (gen_random_uuid(),$1,$2,$3,$4,1,$5,CASE WHEN $5::text IS NOT NULL THEN $6::timestamptz END)
             ON CONFLICT (source_type,identifier_digest) WHERE deleted_at IS NULL DO NOTHING RETURNING *",
        ).bind(terminal).bind(source).bind(digest).bind(hint).bind(input.adb_state).bind(now)
            .fetch_optional(&mut *tx).await?.ok_or(Error::Conflict("device_identifier_conflict",
                "Device identifier changed concurrently"))?;
        let result = Identifier::from_row(&row)?;
        let id = result.identifier_id;
        event(
            &mut tx,
            (
                "target_device.identifier_discovered.v1",
                "target_device.identifier.discover",
            ),
            ("target_device_identifier", id),
            ("terminal", Some(terminal)),
            correlation,
            now,
            json!({"identifier_id":id,"source_terminal_id":terminal,"source_type":source}),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn observe_adb(
        &self,
        authorization: &str,
        items: Vec<AdbObservation>,
    ) -> Result<u64, Error> {
        let ids: Vec<_> = items.iter().map(|item| item.identifier_id).collect();
        if !(1..=100).contains(&ids.len()) || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
        {
            return Err(Error::Invalid(
                "invalid_adb_observation_batch",
                "Batch is invalid",
            ));
        }
        let terminal = crate::credentials::authenticated_identity(&self.pool, authorization)
            .await?
            .ok_or(UNAUTHORIZED)?
            .terminal_id;
        let mut tx = self.pool.begin().await?;
        let owned = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM target_device_identifiers WHERE id=ANY($1)
              AND source_terminal_id=$2 AND source_type='adb_serial' AND deleted_at IS NULL
             ORDER BY id FOR UPDATE",
        )
        .bind(&ids)
        .bind(terminal)
        .fetch_all(&mut *tx)
        .await?;
        if owned.len() != ids.len() {
            return Err(Error::Conflict(
                "adb_observation_identifier_not_owned",
                "Identifier is not active for terminal",
            ));
        }
        let changed = sqlx::query(
            "UPDATE target_device_identifiers i SET adb_state=obs.adb_state,observed_at=$2
             FROM jsonb_to_recordset($1) AS obs(identifier_id uuid,adb_state text)
             WHERE i.id=obs.identifier_id AND (i.observed_at IS NULL OR i.observed_at<=$2)",
        )
        .bind(Json(items))
        .bind(Utc::now())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(changed.rows_affected())
    }

    pub(crate) async fn bind(
        &self,
        device: Uuid,
        id: Uuid,
        version: i32,
        correlation: Uuid,
    ) -> Result<Identifier, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        locked(&mut tx, device).await?;
        let identifier = get(&mut tx, id, true).await?;
        if let Some(target) = identifier.target_device_id {
            if target != device {
                return Err(Error::Conflict(
                    "device_identifier_already_bound",
                    "Device identifier is already bound to another target device",
                ));
            }
            tx.commit().await?;
            return Ok(identifier);
        }
        let result = bind_identifier(&mut tx, id, version, device, now).await?;
        event(
            &mut tx,
            (
                "target_device.identifier_bound.v1",
                "target_device.identifier.bind",
            ),
            ("target_device", device),
            ("operator", None),
            correlation,
            now,
            json!({"device_id":device,"identifier_id":id,"source_type":result.source_type}),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn connect(
        &self,
        id: Uuid,
        version: i32,
        name: &str,
        correlation: Uuid,
    ) -> Result<Device, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let terminal = get(&mut tx, id, false).await?.source_terminal_id;
        let (kind, service, acceptance) = sqlx::query_as::<_, (String, String, String)>(
            "SELECT terminal_type,service_status,acceptance_status FROM terminals
             WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(terminal)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(TERMINAL_MISSING)?;
        let identifier = get(&mut tx, id, true).await?;
        if kind != "linux" || identifier.source_type != "adb_serial" {
            return Err(Error::Conflict(
                "adb_linux_required",
                "Only Linux ADB discoveries can be connected",
            ));
        }
        if let Some(target) = identifier.target_device_id {
            let existing =
                sqlx::query("SELECT * FROM target_devices WHERE id=$1 AND deleted_at IS NULL")
                    .bind(target)
                    .fetch_optional(&mut *tx)
                    .await?
                    .as_ref()
                    .map(Device::from_row)
                    .transpose()?;
            if let Some(existing) = existing
                .filter(|d| d.mode == Mode::Mounted && d.managing_terminal_id == Some(terminal))
            {
                tx.commit().await?;
                return Ok(existing);
            }
            return Err(Error::Conflict(
                "target_already_associated",
                "Existing association requires its own handover workflow",
            ));
        }
        if identifier.row_version != version {
            return Err(Error::Conflict(
                "stale_device_identifier",
                "Device discovery changed; refresh before connecting",
            ));
        }
        if service != "online" || acceptance != "accepting" {
            return Err(Error::Conflict(
                "terminal_unavailable",
                "Terminal must be online and accepting work",
            ));
        }
        let device = insert(&mut tx, name, now).await?;
        let device_id = device.device_id;
        bind_identifier(&mut tx, id, version, device_id, now).await?;
        let result = update_mode(
            &mut tx,
            device_id,
            device.row_version,
            Mode::Mounted,
            Some(terminal),
            now,
        )
        .await?
        .ok_or(Error::Conflict(
            "stale_target_device",
            "Device association changed concurrently",
        ))?;
        event(
            &mut tx,
            (
                "target_device.adb_connected.v1",
                "target_device.adb.connect",
            ),
            ("target_device", device_id),
            ("operator", None),
            correlation,
            now,
            json!({"device_id":device_id,"identifier_id":id,"terminal_id":terminal}),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }
}

pub(crate) fn protected_identifier(source: &str, raw: &str) -> Result<(String, String), Error> {
    let normalized =
        raw.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    if normalized.is_empty() {
        return Err(Error::Invalid(
            "empty_device_identifier",
            "Device identifier cannot be empty",
        ));
    }
    let digest = format!("{:x}", Sha256::digest(format!("{source}\0{normalized}")));
    let hint = if let Some((offset, _)) = normalized
        .char_indices()
        .rev()
        .nth(7)
        .filter(|(offset, _)| *offset > 0)
    {
        format!("…{}", &normalized[offset..])
    } else {
        normalized.to_owned()
    };
    Ok((digest, hint))
}

async fn get(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    lock: bool,
) -> Result<Identifier, Error> {
    let suffix = if lock { " FOR UPDATE" } else { "" };
    let query = format!(
        "SELECT * FROM target_device_identifiers WHERE id=$1 AND deleted_at IS NULL{suffix}"
    );
    let row = sqlx::query(&query)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(IDENTIFIER_MISSING)?;
    Ok(Identifier::from_row(&row)?)
}

async fn bind_identifier(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    version: i32,
    device: Uuid,
    now: DateTime<Utc>,
) -> Result<Identifier, Error> {
    let row=sqlx::query(
        "UPDATE target_device_identifiers SET target_device_id=$3,bound_at=$4,row_version=row_version+1
         WHERE id=$1 AND row_version=$2 AND target_device_id IS NULL AND deleted_at IS NULL RETURNING *",
    ).bind(id).bind(version).bind(device).bind(now).fetch_optional(&mut **tx).await?.ok_or(IDENTIFIER_CHANGED)?;
    Ok(Identifier::from_row(&row)?)
}
