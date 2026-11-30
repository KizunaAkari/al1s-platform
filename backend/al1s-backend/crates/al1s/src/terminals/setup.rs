use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use super::{Error, Store};

const UNKNOWN: Error = Error::Missing("setup_check_not_found", "Setup Check not found");
const UNKNOWN_ANDROID: Error =
    Error::Missing("android_terminal_not_found", "Android Terminal not found");
const BUSY: Error = Error::Conflict("setup_check_busy", "A setup check is already running");
const DIFFERENT_REPORT: Error = Error::Conflict(
    "setup_check_report_conflict",
    "Completed check report differs",
);
const GENERATION_CHANGED: Error = Error::Conflict(
    "setup_check_instance_changed",
    "Setup check generation changed",
);

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ManufacturerPolicy {
    #[default]
    Unverifiable,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Facts {
    secure_lock: bool,
    provider_ready: bool,
    battery_exempt: bool,
    notifications_allowed: bool,
    wireless_recovery_enabled: bool,
    #[serde(default)]
    manufacturer_policy: ManufacturerPolicy,
}

impl Facts {
    fn digest(&self) -> String {
        // Match json.dumps(asdict(facts), sort_keys=True) for durable replays.
        let json = format!(
            "{{\"battery_exempt\": {}, \"manufacturer_policy\": \"unverifiable\", \"notifications_allowed\": {}, \"provider_ready\": {}, \"secure_lock\": {}, \"wireless_recovery_enabled\": {}}}",
            self.battery_exempt,
            self.notifications_allowed,
            self.provider_ready,
            self.secure_lock,
            self.wireless_recovery_enabled,
        );
        format!("{:x}", Sha256::digest(json.as_bytes()))
    }
}

#[derive(Serialize)]
pub(crate) struct Record {
    request_id: Uuid,
    terminal_id: Uuid,
    status: String,
    source: String,
    requested_at: DateTime<Utc>,
    claimed_at: Option<DateTime<Utc>>,
    instance_id: Option<Uuid>,
    completed_at: Option<DateTime<Utc>>,
    facts: Option<Facts>,
    #[serde(skip)]
    hash: Option<String>,
}

impl Record {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let status = row.try_get::<String, _>("status")?;
        let facts = if status == "completed" {
            let flag = |name| -> Result<_, sqlx::Error> {
                Ok(row.try_get::<Option<bool>, _>(name)?.unwrap_or_default())
            };
            Some(Facts {
                secure_lock: flag("secure_lock")?,
                provider_ready: flag("provider_ready")?,
                battery_exempt: flag("battery_exempt")?,
                notifications_allowed: flag("notifications_allowed")?,
                wireless_recovery_enabled: flag("wireless_recovery_enabled")?,
                manufacturer_policy: ManufacturerPolicy::Unverifiable,
            })
        } else {
            None
        };
        Ok(Self {
            request_id: row.try_get("id")?,
            terminal_id: row.try_get("terminal_id")?,
            status,
            source: row.try_get("source")?,
            requested_at: row.try_get("requested_at")?,
            claimed_at: row.try_get("claimed_at")?,
            instance_id: row.try_get("instance_id")?,
            completed_at: row.try_get("completed_at")?,
            hash: row.try_get("result_hash")?,
            facts,
        })
    }

    fn check_claim(&self, instance: Uuid, now: DateTime<Utc>) -> Result<(), Error> {
        if self.status == "claimed"
            && self.instance_id != Some(instance)
            && self
                .claimed_at
                .is_some_and(|at| now < at + TimeDelta::seconds(60))
        {
            return Err(BUSY);
        }
        Ok(())
    }

    fn check_report(&self, instance: Uuid, digest: &str) -> Result<bool, Error> {
        if self.status == "completed" {
            if self.hash.as_deref() != Some(digest) || self.instance_id != Some(instance) {
                return Err(DIFFERENT_REPORT);
            }
            return Ok(false);
        }
        if self.status != "claimed" || self.instance_id != Some(instance) {
            return Err(GENERATION_CHANGED);
        }
        Ok(true)
    }
}

impl Store {
    pub(crate) async fn request_setup(
        &self,
        terminal: Uuid,
        manual: bool,
    ) -> Result<Option<Record>, Error> {
        let mut tx = self.pool.begin().await?;
        let kind = sqlx::query_scalar::<_, String>(
            "SELECT terminal_type FROM terminals WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(terminal)
        .fetch_optional(&mut *tx)
        .await?;
        if kind.as_deref() != Some("android") {
            return Err(UNKNOWN_ANDROID);
        }
        if let Some(row) = sqlx::query(
            "SELECT * FROM terminal_setup_checks WHERE terminal_id=$1 AND status IN ('pending','claimed') LIMIT 1",
        ).bind(terminal).fetch_optional(&mut *tx).await? {
            tx.commit().await?;
            return Ok(Some(Record::from_row(&row)?));
        }
        let now = Utc::now();
        if !manual {
            let recently_completed = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM terminal_setup_checks
                    WHERE terminal_id=$1 AND status='completed' AND completed_at>$2)",
            )
            .bind(terminal)
            .bind(now - TimeDelta::hours(24))
            .fetch_one(&mut *tx)
            .await?;
            if recently_completed {
                tx.commit().await?;
                return Ok(None);
            }
        }
        let row = sqlx::query(
            "INSERT INTO terminal_setup_checks (id,terminal_id,status,source,requested_at,row_version)
             VALUES (gen_random_uuid(),$1,'pending',$2,$3,1) RETURNING *",
        ).bind(terminal).bind(if manual {"manual"} else {"automatic"}).bind(now)
            .fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(Some(Record::from_row(&row)?))
    }

    pub(crate) async fn claim_setup(
        &self,
        terminal: Uuid,
        request: Uuid,
        instance: Uuid,
    ) -> Result<Record, Error> {
        let mut tx = self.pool.begin().await?;
        let check = owned(&mut tx, terminal, request).await?;
        if check.status == "completed" {
            tx.commit().await?;
            return Ok(check);
        }
        let now = Utc::now();
        check.check_claim(instance, now)?;
        let row = sqlx::query(
            "UPDATE terminal_setup_checks SET status='claimed',instance_id=$2,
               claimed_at=$3,row_version=row_version+1 WHERE id=$1 RETURNING *",
        )
        .bind(request)
        .bind(instance)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Record::from_row(&row)?)
    }

    pub(crate) async fn complete_setup(
        &self,
        terminal: Uuid,
        request: Uuid,
        instance: Uuid,
        facts: Facts,
    ) -> Result<Record, Error> {
        let mut tx = self.pool.begin().await?;
        let check = owned(&mut tx, terminal, request).await?;
        let digest = facts.digest();
        if !check.check_report(instance, &digest)? {
            tx.commit().await?;
            return Ok(check);
        }
        let row = sqlx::query(
            "UPDATE terminal_setup_checks SET status='completed',completed_at=$2,result_hash=$3,
                 secure_lock=$4,provider_ready=$5,battery_exempt=$6,notifications_allowed=$7,
                 wireless_recovery_enabled=$8,manufacturer_policy='unverifiable',
                 row_version=row_version+1 WHERE id=$1 RETURNING *",
        )
        .bind(request)
        .bind(Utc::now())
        .bind(digest)
        .bind(facts.secure_lock)
        .bind(facts.provider_ready)
        .bind(facts.battery_exempt)
        .bind(facts.notifications_allowed)
        .bind(facts.wireless_recovery_enabled)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Record::from_row(&row)?)
    }

    pub(crate) async fn latest_setup(&self, terminal: Uuid) -> Result<Option<Record>, Error> {
        Ok(sqlx::query(
            "SELECT * FROM terminal_setup_checks WHERE terminal_id=$1
             ORDER BY requested_at DESC,id DESC LIMIT 1",
        )
        .bind(terminal)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(Record::from_row)
        .transpose()?)
    }
}

async fn owned(
    tx: &mut Transaction<'_, Postgres>,
    terminal: Uuid,
    request: Uuid,
) -> Result<Record, Error> {
    let row = sqlx::query(
        "SELECT * FROM terminal_setup_checks WHERE id=$1 AND terminal_id=$2 FOR UPDATE",
    )
    .bind(request)
    .bind(terminal)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(UNKNOWN)?;
    Ok(Record::from_row(&row)?)
}

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/setup_check.rs"]
mod setup_check_tests;
