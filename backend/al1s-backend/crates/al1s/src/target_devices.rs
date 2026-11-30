use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use crate::terminals::{Error, event};

mod discoveries;
pub(crate) use discoveries::{AdbObservation, Discover, protected_identifier};

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/target_devices.rs"]
mod target_device_tests;

const MISSING: Error = Error::Missing("target_device_not_found", "Target Device not found");
const TERMINAL_MISSING: Error = Error::Missing("terminal_not_found", "Terminal not found");
const CHANGED: Error = Error::Conflict("stale_target_device", "Target device changed concurrently");

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    Unassigned,
    Standalone,
    Mounted,
}

impl Mode {
    fn decode(value: &str) -> Result<Self, sqlx::Error> {
        match value {
            "unassigned" => Ok(Self::Unassigned),
            "standalone" => Ok(Self::Standalone),
            "mounted" => Ok(Self::Mounted),
            _ => Err(sqlx::Error::Protocol(
                "unexpected target device mode".into(),
            )),
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Unassigned => "unassigned",
            Self::Standalone => "standalone",
            Self::Mounted => "mounted",
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Device {
    device_id: Uuid,
    display_name: String,
    platform: String,
    mode: Mode,
    managing_terminal_id: Option<Uuid>,
    row_version: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    #[serde(flatten)]
    availability: Availability,
}

impl Device {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            device_id: row.try_get("id")?,
            display_name: row.try_get("display_name")?,
            platform: row.try_get("platform")?,
            mode: Mode::decode(row.try_get("mode")?)?,
            managing_terminal_id: row.try_get("managing_terminal_id")?,
            row_version: row.try_get("row_version")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            availability: Availability::unknown("not_observed"),
        })
    }
}

#[derive(Serialize)]
struct Availability {
    availability: &'static str,
    availability_reason: Option<&'static str>,
    availability_observed_at: Option<DateTime<Utc>>,
}

impl Availability {
    const fn unknown(reason: &'static str) -> Self {
        Self {
            availability: "unknown",
            availability_reason: Some(reason),
            availability_observed_at: None,
        }
    }
    fn from_observation(
        mode: Mode,
        status: Option<&str>,
        signal: Option<&str>,
        observed: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Self {
        if mode == Mode::Unassigned {
            return Self::unknown("not_mounted");
        }
        if status != Some("online") {
            return Self::unknown("terminal_offline");
        }
        let Some(observed) = observed else {
            return Self::unknown("not_observed");
        };
        let (availability, reason) = if observed < now - TimeDelta::seconds(30) {
            ("unknown", Some("adb_observation_stale"))
        } else {
            match signal {
                Some("device") => ("connected", None),
                Some("unauthorized") => ("unauthorized", Some("adb_unauthorized")),
                Some("offline") => ("disconnected", Some("adb_offline")),
                _ => ("unknown", Some("adb_state_unknown")),
            }
        };
        Self {
            availability,
            availability_reason: reason,
            availability_observed_at: Some(observed),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Page {
    items: Vec<Device>,
    next_cursor: Option<Uuid>,
}

#[derive(Clone)]
pub(crate) struct Store {
    pool: PgPool,
}

impl Store {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn available(
        &self,
        exact: Option<Uuid>,
        after: Option<Uuid>,
        limit: u8,
    ) -> Result<Vec<Device>, Error> {
        let rows=sqlx::query(
            "WITH page AS (
                 SELECT * FROM target_devices WHERE deleted_at IS NULL
                   AND ($1::uuid IS NULL OR id=$1) AND ($2::uuid IS NULL OR id>$2)
                 ORDER BY id LIMIT $3
             )
             SELECT d.*,t.service_status,
               CASE WHEN d.mode='standalone' THEN CASE WHEN p.control_ready THEN 'device' ELSE 'offline' END
                 ELSE a.adb_state END AS signal,
               CASE WHEN d.mode='standalone' THEN p.observed_at ELSE a.observed_at END AS observed_at
             FROM page d LEFT JOIN terminals t ON t.id=d.managing_terminal_id
             LEFT JOIN device_paths p ON p.device_id=d.id AND p.terminal_id=d.managing_terminal_id AND p.kind='android'
             LEFT JOIN LATERAL (
                SELECT i.adb_state,i.observed_at FROM target_device_identifiers i
                WHERE i.target_device_id=d.id AND i.source_terminal_id=d.managing_terminal_id
                  AND i.source_type='adb_serial' AND i.deleted_at IS NULL AND i.observed_at IS NOT NULL
                ORDER BY i.observed_at DESC LIMIT 1
             ) a ON d.mode='mounted' ORDER BY d.id",
        ).bind(exact).bind(after).bind(i64::from(limit)).fetch_all(&self.pool).await?;
        let now = Utc::now();
        rows.iter()
            .map(|row| {
                let mut device = Device::from_row(row)?;
                device.availability = Availability::from_observation(
                    device.mode,
                    row.try_get("service_status")?,
                    row.try_get("signal")?,
                    row.try_get("observed_at")?,
                    now,
                );
                Ok(device)
            })
            .collect()
    }

    pub(crate) async fn view(&self, id: Uuid) -> Result<Device, Error> {
        self.available(Some(id), None, 1)
            .await?
            .pop()
            .ok_or(MISSING)
    }

    pub(crate) async fn list(&self, after: Option<Uuid>, limit: u8) -> Result<Page, Error> {
        let items = self.available(None, after, limit).await?;
        let next_cursor = items
            .last()
            .filter(|_| items.len() == usize::from(limit))
            .map(|end| end.device_id);
        Ok(Page { items, next_cursor })
    }

    pub(crate) async fn create(&self, name: &str, correlation: Uuid) -> Result<Device, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let device = insert(&mut tx, name, now).await?;
        event(
            &mut tx,
            ("target_device.created.v1", "target_device.create"),
            ("target_device", device.device_id),
            ("operator", None),
            correlation,
            now,
            json!({"device_id":device.device_id,"platform":"android"}),
        )
        .await?;
        tx.commit().await?;
        Ok(device)
    }

    pub(crate) async fn rename(
        &self,
        id: Uuid,
        version: i32,
        display_name: &str,
        correlation: Uuid,
    ) -> Result<Device, Error> {
        let stale = Error::Conflict(
            "stale_target_device",
            "Phone changed; refresh before renaming",
        );
        let name = display_name
            .trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
        if !(1..=120).contains(&name.chars().count()) {
            return Err(Error::Invalid(
                "invalid_target_device_name",
                "Phone name must be 1..120 characters",
            ));
        }
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let device = locked(&mut tx, id).await?;
        if device.row_version != version {
            return Err(stale);
        }
        if device.display_name == name {
            tx.commit().await?;
            return Ok(device);
        }
        let row = sqlx::query(
            "UPDATE target_devices SET display_name=$3,updated_at=$4,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL RETURNING *",
        )
        .bind(id)
        .bind(version)
        .bind(name)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(stale)?;
        let result = Device::from_row(&row)?;
        event(
            &mut tx,
            (
                "target_device.display_name_changed.v1",
                "target_device.display_name.update",
            ),
            ("target_device", id),
            ("operator", None),
            correlation,
            now,
            json!({"device_id":id,"row_version":result.row_version}),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn set_mode(
        &self,
        id: Uuid,
        version: i32,
        mode: Mode,
        manager: Option<Uuid>,
        correlation: Uuid,
    ) -> Result<Device, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let device = locked(&mut tx, id).await?;
        if device.row_version != version {
            return Err(Error::Conflict(
                "stale_target_device",
                "Target device version is stale",
            ));
        }
        if device.mode == mode && device.managing_terminal_id == manager {
            tx.commit().await?;
            return Ok(device);
        }
        if device.mode != Mode::Unassigned && mode != Mode::Unassigned {
            return Err(Error::Conflict(
                "target_mode_direct_switch_forbidden",
                "Target device must be unassigned before changing execution subject",
            ));
        }
        let pending=sqlx::query_scalar::<_,bool>(
            "SELECT EXISTS(SELECT 1 FROM device_authorities a JOIN device_paths p
               ON p.device_id=a.device_id AND p.terminal_id=a.holder_terminal_id AND p.authority_protocol=1
               WHERE a.device_id=$1 AND a.state IN ('active','releasing'))
              OR EXISTS(SELECT 1 FROM executions WHERE target_device_id=$1 AND status IN ('waiting','queued','running'))
              OR EXISTS(SELECT 1 FROM offline_start_permits WHERE target_device_id=$1 AND status='issued'
                         AND ($2::uuid IS NULL OR terminal_id=$2))
              OR EXISTS(SELECT 1 FROM interactive_sessions WHERE device_id=$1 AND status IN ('pending','active','closing'))
              OR EXISTS(SELECT 1 FROM maa_quick_test_sessions WHERE target_device_id=$1 AND status IN ('issued','claimed')
                         AND ($2::uuid IS NULL OR terminal_id=$2))",
        ).bind(id).bind(device.managing_terminal_id).fetch_one(&mut *tx).await?;
        if pending {
            return Err(Error::Conflict(
                "target_control_pending",
                "Coordinated input authority, tasks, permits and editor sessions must be released before changing execution subject",
            ));
        }
        let managers = manager_ids(&mut tx, device.managing_terminal_id, manager, mode).await?;
        sqlx::query(
            "UPDATE execution_leases SET released_at=$3,row_version=row_version+1
             WHERE (target_device_id=$1 OR terminal_id=ANY($2)) AND released_at IS NULL AND expires_at<=$3",
        ).bind(id).bind(&managers).bind(now).execute(&mut *tx).await?;
        let (target_busy,manager_busy)=sqlx::query_as::<_,(bool,bool)>(
            "SELECT EXISTS(SELECT 1 FROM execution_leases WHERE target_device_id=$1 AND released_at IS NULL AND expires_at>$3),
                    EXISTS(SELECT 1 FROM execution_leases WHERE terminal_id=ANY($2) AND released_at IS NULL AND expires_at>$3)",
        ).bind(id).bind(&managers).bind(now).fetch_one(&mut *tx).await?;
        if target_busy {
            return Err(Error::Conflict(
                "target_device_in_use",
                "Target device has an active lease",
            ));
        }
        if manager_busy {
            return Err(Error::Conflict(
                "target_manager_in_use",
                "Managing terminal has an active lease",
            ));
        }
        let updated = update_mode(&mut tx, id, version, mode, manager, now)
            .await?
            .ok_or(CHANGED)?;
        event(&mut tx,("target_device.mode_changed.v1","target_device.mode.change"),("target_device",id),("operator",None),
            correlation,now,json!({"device_id":id,"mode":mode,"managing_terminal_id":manager,"row_version":updated.row_version})).await?;
        tx.commit().await?;
        Ok(updated)
    }
}

async fn manager_ids(
    tx: &mut Transaction<'_, Postgres>,
    previous: Option<Uuid>,
    manager: Option<Uuid>,
    mode: Mode,
) -> Result<Vec<Uuid>, Error> {
    if mode == Mode::Unassigned && manager.is_some() {
        return Err(Error::Invalid(
            "unassigned_target_has_manager",
            "Unassigned target device cannot have a managing terminal",
        ));
    }
    if mode != Mode::Unassigned && manager.is_none() {
        return Err(Error::Invalid(
            "target_manager_required",
            "Target mode requires a managing terminal",
        ));
    }
    let mut ids: Vec<_> = previous.into_iter().chain(manager).collect();
    ids.sort_unstable();
    ids.dedup();
    let kinds = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id,terminal_type FROM terminals
         WHERE id=ANY($1) AND deleted_at IS NULL ORDER BY id FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    if ids.len() != kinds.len() {
        return Err(TERMINAL_MISSING);
    }
    if let Some((_, kind)) = kinds.iter().find(|(id, _)| Some(*id) == manager) {
        let (expected, message) = match mode {
            Mode::Standalone => ("android", "standalone mode requires a android terminal"),
            _ => ("linux", "mounted mode requires a linux terminal"),
        };
        if kind != expected {
            return Err(Error::Conflict(
                "target_mode_terminal_type_mismatch",
                message,
            ));
        }
    }
    Ok(ids)
}

async fn locked(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Device, Error> {
    let row =
        sqlx::query("SELECT * FROM target_devices WHERE id=$1 AND deleted_at IS NULL FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(MISSING)?;
    Ok(Device::from_row(&row)?)
}

async fn insert(
    tx: &mut Transaction<'_, Postgres>,
    name: &str,
    now: DateTime<Utc>,
) -> Result<Device, Error> {
    let row = sqlx::query(
        "INSERT INTO target_devices (id,display_name,platform,mode,row_version,updated_at)
         VALUES (gen_random_uuid(),$1,'android','unassigned',1,$2) RETURNING *",
    )
    .bind(name)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Device::from_row(&row)?)
}

async fn update_mode(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    version: i32,
    mode: Mode,
    manager: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<Device>, Error> {
    let row=sqlx::query(
        "UPDATE target_devices SET mode=$3,managing_terminal_id=$4,updated_at=$5,row_version=row_version+1
         WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL AND NOT EXISTS(
           SELECT 1 FROM interactive_sessions WHERE device_id=$1 AND status IN ('pending','active','closing')
         ) RETURNING *",
    ).bind(id).bind(version).bind(mode.as_str()).bind(manager).bind(now).fetch_optional(&mut **tx).await?;
    Ok(row.as_ref().map(Device::from_row).transpose()?)
}
