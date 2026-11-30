use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, MissedTickBehavior, interval};
use uuid::Uuid;

mod capability;
mod registration;
mod setup;
pub(crate) use capability::PublishCapability;
pub(crate) use registration::{GrantRequest, Registration};
pub(crate) use setup::Facts as SetupFacts;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/terminal_lifecycle.rs"]
mod terminal_lifecycle_tests;

use crate::credentials::{bearer, new_secret, verify};
use crate::retained_logs::{Level, LocalLog};

#[derive(Debug)]
pub(crate) enum Error {
    Authentication(&'static str, &'static str),
    Invalid(&'static str, &'static str),
    Missing(&'static str, &'static str),
    Conflict(&'static str, &'static str),
    Database(sqlx::Error),
    Internal,
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

const UNKNOWN: Error = Error::Missing("terminal_not_found", "Terminal not found");
const INVALID_CREDENTIAL: Error = Error::Authentication(
    "invalid_terminal_credential",
    "Terminal credential is invalid",
);
const STALE: Error = Error::Conflict("stale_terminal", "Terminal version is stale");
const CHANGED: Error = Error::Conflict("stale_terminal", "Terminal changed concurrently");
const NOT_OFFLINE: (&str, &str) = (
    "terminal_not_offline",
    "Terminal must be offline before deletion",
);
const IN_USE: (&str, &str) = ("terminal_in_use", "Terminal has an active lease");
const HAS_TARGETS: (&str, &str) = (
    "terminal_manages_target_devices",
    "Reassign target devices before deleting this terminal",
);

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Linux,
    Android,
}

impl Kind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Android => "android",
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Service {
    Online,
    Offline,
}

impl Service {
    fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Acceptance {
    Accepting,
    Draining,
    Disabled,
}

impl Acceptance {
    fn as_str(self) -> &'static str {
        match self {
            Self::Accepting => "accepting",
            Self::Draining => "draining",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Storage {
    pub directory: String,
    pub total_bytes: i64,
    pub used_bytes: i64,
    pub available_bytes: i64,
}

impl Storage {
    pub(crate) fn valid(&self) -> bool {
        (1..=1024).contains(&self.directory.chars().count())
            && self.total_bytes > 0
            && self.used_bytes >= 0
            && self.available_bytes >= 0
            && self
                .used_bytes
                .checked_add(self.available_bytes)
                .is_some_and(|used| used <= self.total_bytes)
    }

    fn low(&self, previously_low: bool) -> bool {
        let available = i128::from(self.available_bytes) * 100;
        let total = i128::from(self.total_bytes);
        available < total * 25 && (previously_low || available < total * 20)
    }
}

#[derive(Serialize)]
pub(crate) struct Terminal {
    pub terminal_id: Uuid,
    installation_id: Uuid,
    terminal_type: String,
    display_name: String,
    service_status: String,
    acceptance_status: String,
    agent_version: String,
    current_capability_profile_id: Option<Uuid>,
    pub row_version: i32,
    name_version: i32,
    created_at: DateTime<Utc>,
    last_seen_at: Option<DateTime<Utc>>,
    storage: Option<Storage>,
    storage_observed_at: Option<DateTime<Utc>>,
    storage_probe_ok: bool,
    #[serde(skip)]
    storage_alert_active: bool,
}

impl Terminal {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let storage = match (
            row.try_get::<Option<String>, _>("storage_directory")?,
            row.try_get::<Option<i64>, _>("storage_total_bytes")?,
            row.try_get::<Option<i64>, _>("storage_used_bytes")?,
            row.try_get::<Option<i64>, _>("storage_available_bytes")?,
        ) {
            (Some(directory), Some(total_bytes), Some(used_bytes), Some(available_bytes)) => {
                Some(Storage {
                    directory,
                    total_bytes,
                    used_bytes,
                    available_bytes,
                })
            }
            _ => None,
        };
        Ok(Self {
            terminal_id: row.try_get("id")?,
            installation_id: row.try_get("installation_id")?,
            terminal_type: row.try_get("terminal_type")?,
            display_name: row.try_get("display_name")?,
            service_status: row.try_get("service_status")?,
            acceptance_status: row.try_get("acceptance_status")?,
            agent_version: row.try_get("agent_version")?,
            current_capability_profile_id: row.try_get("current_capability_profile_id")?,
            row_version: row.try_get("row_version")?,
            name_version: row.try_get("name_version")?,
            created_at: row.try_get("created_at")?,
            last_seen_at: row.try_get("last_seen_at")?,
            storage,
            storage_observed_at: row.try_get("storage_observed_at")?,
            storage_probe_ok: row.try_get("storage_probe_ok")?,
            storage_alert_active: row.try_get("storage_alert_active")?,
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct Heartbeat {
    pub expected_version: i32,
    service_status: Service,
    acceptance_status: Acceptance,
    pub agent_version: String,
    pub storage: Option<Storage>,
}

#[derive(Serialize)]
pub(crate) struct Rotated {
    terminal: Terminal,
    credential: String,
}

#[derive(Serialize)]
struct Managed {
    #[serde(flatten)]
    terminal: Terminal,
    delete: DeleteAvailability,
}

#[derive(Serialize)]
struct DeleteAvailability {
    allowed: bool,
    refusal_code: Option<&'static str>,
    refusal_message: Option<&'static str>,
}

#[derive(Serialize)]
pub(crate) struct TerminalPage {
    items: Vec<Managed>,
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

    pub(crate) async fn identity(
        &self,
        authorization: &str,
    ) -> Result<crate::credentials::Identity, Error> {
        crate::credentials::authenticated_identity(&self.pool, authorization)
            .await?
            .ok_or(INVALID_CREDENTIAL)
    }

    pub(crate) async fn heartbeat(
        &self,
        id: Uuid,
        authorization: &str,
        input: Heartbeat,
        correlation: Uuid,
    ) -> Result<Terminal, Error> {
        let digest = self.verify_credential(id, authorization).await?;
        let mut tx = self.pool.begin().await?;
        let previous = lock_authenticated(&mut tx, id, &digest).await?;
        if input.expected_version > previous.row_version {
            return Err(STALE);
        }
        let now = Utc::now();
        let storage = input.storage.as_ref();
        let alert = storage.is_some_and(|storage| storage.low(previous.storage_alert_active));
        let row = sqlx::query(
            "UPDATE terminals SET service_status=$3, acceptance_status=$4, agent_version=$5,
                last_seen_at=$6, storage_probe_ok=$7, row_version=row_version+1,
                storage_directory=COALESCE($8,storage_directory),
                storage_total_bytes=COALESCE($9,storage_total_bytes),
                storage_used_bytes=COALESCE($10,storage_used_bytes),
                storage_available_bytes=COALESCE($11,storage_available_bytes),
                storage_observed_at=CASE WHEN $7 THEN $6 ELSE storage_observed_at END,
                storage_alert_active=CASE WHEN $7 THEN $12 ELSE storage_alert_active END
             WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL RETURNING *",
        )
        .bind(id)
        .bind(previous.row_version)
        .bind(input.service_status.as_str())
        .bind(input.acceptance_status.as_str())
        .bind(input.agent_version)
        .bind(now)
        .bind(storage.is_some())
        .bind(storage.map(|s| &s.directory))
        .bind(storage.map(|s| s.total_bytes))
        .bind(storage.map(|s| s.used_bytes))
        .bind(storage.map(|s| s.available_bytes))
        .bind(alert)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(CHANGED)?;
        let updated = Terminal::from_row(&row)?;
        if let Some(storage) = storage.filter(|_| alert && !previous.storage_alert_active) {
            event(&mut tx, ("terminal.storage_low.v1","terminal.storage_low"), ("terminal",id),
                ("terminal",Some(id)), correlation, now,
                json!({"total_bytes":storage.total_bytes,"available_bytes":storage.available_bytes}),
            ).await?;
        }
        event(&mut tx, ("terminal.status_changed.v1","terminal.heartbeat"), ("terminal",id),
            ("terminal",Some(id)), correlation, now,
            json!({"terminal_id":id,"service_status":updated.service_status,
                   "acceptance_status":updated.acceptance_status,"row_version":updated.row_version}),
        ).await?;
        tx.commit().await?;
        Ok(updated)
    }

    pub(crate) async fn rename(
        &self,
        id: Uuid,
        version: i32,
        submitted_name: &str,
        correlation: Uuid,
    ) -> Result<Terminal, Error> {
        let name = submitted_name
            .trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
        if !(1..=120).contains(&name.chars().count()) {
            return Err(Error::Invalid(
                "invalid_terminal_name",
                "Terminal name must be 1..120 characters",
            ));
        }
        let mut tx = self.pool.begin().await?;
        let previous = lock_terminal(&mut tx, id).await?.ok_or(UNKNOWN)?;
        if previous.name_version != version {
            return Err(CHANGED);
        }
        let row = sqlx::query(
            "UPDATE terminals SET display_name=$3,name_is_custom=true,name_version=name_version+1,
                row_version=row_version+1
             WHERE id=$1 AND name_version=$2 AND deleted_at IS NULL RETURNING *",
        )
        .bind(id)
        .bind(version)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(CHANGED)?;
        let updated = Terminal::from_row(&row)?;
        event(
            &mut tx,
            (
                "terminal.display_name_changed.v1",
                "terminal.display_name.update",
            ),
            ("terminal", id),
            ("operator", None),
            correlation,
            Utc::now(),
            json!({"terminal_id":id,"row_version":updated.row_version}),
        )
        .await?;
        tx.commit().await?;
        Ok(updated)
    }

    pub(crate) async fn rotate(
        &self,
        id: Uuid,
        authorization: &str,
        version: i32,
        correlation: Uuid,
    ) -> Result<Rotated, Error> {
        let digest = self.verify_credential(id, authorization).await?;
        let (secret, replacement) = new_secret().await.map_err(|_| Error::Internal)?;
        let mut tx = self.pool.begin().await?;
        let terminal = lock_authenticated(&mut tx, id, &digest).await?;
        if terminal.row_version != version {
            return Err(STALE);
        }
        let now = Utc::now();
        let row = sqlx::query(
            "UPDATE terminals SET last_seen_at=$3,storage_probe_ok=false,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL RETURNING *",
        )
        .bind(id)
        .bind(version)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(CHANGED)?;
        let updated = Terminal::from_row(&row)?;
        replace_credential(&mut tx, id, &replacement, now).await?;
        event(
            &mut tx,
            (
                "terminal.credential_rotated.v1",
                "terminal.credential.rotate",
            ),
            ("terminal", id),
            ("terminal", Some(id)),
            correlation,
            now,
            json!({"terminal_id":id,"row_version":updated.row_version}),
        )
        .await?;
        tx.commit().await?;
        Ok(Rotated {
            terminal: updated,
            credential: format!("{id}.{secret}"),
        })
    }

    pub(crate) async fn list(&self, after: Option<Uuid>, limit: u8) -> Result<TerminalPage, Error> {
        let rows = sqlx::query(
            "WITH page AS (
               SELECT * FROM terminals WHERE deleted_at IS NULL
                 AND ($1::uuid IS NULL OR id>$1) ORDER BY id LIMIT $2
             )
             SELECT p.*, EXISTS(SELECT 1 FROM execution_leases l
                 WHERE l.terminal_id=p.id AND l.released_at IS NULL AND l.expires_at>$3) has_lease,
               EXISTS(SELECT 1 FROM target_devices d
                 WHERE d.managing_terminal_id=p.id AND d.deleted_at IS NULL) has_targets
             FROM page p ORDER BY p.id",
        )
        .bind(after)
        .bind(i64::from(limit))
        .bind(Utc::now())
        .fetch_all(&self.pool)
        .await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in &rows {
            let terminal = Terminal::from_row(row)?;
            let refusal = if terminal.service_status != "offline" {
                Some(NOT_OFFLINE)
            } else if row.try_get("has_lease")? {
                Some(IN_USE)
            } else if row.try_get("has_targets")? {
                Some(HAS_TARGETS)
            } else {
                None
            };
            items.push(Managed {
                terminal,
                delete: DeleteAvailability {
                    allowed: refusal.is_none(),
                    refusal_code: refusal.map(|error| error.0),
                    refusal_message: refusal.map(|error| error.1),
                },
            });
        }
        let next_cursor = items
            .last()
            .filter(|_| items.len() == usize::from(limit))
            .map(|item| item.terminal.terminal_id);
        Ok(TerminalPage { items, next_cursor })
    }

    pub(crate) async fn delete(
        &self,
        id: Uuid,
        version: i32,
        correlation: Uuid,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        let terminal = lock_terminal(&mut tx, id).await?.ok_or(UNKNOWN)?;
        if terminal.service_status != "offline" {
            return Err(Error::Conflict(NOT_OFFLINE.0, NOT_OFFLINE.1));
        }
        if terminal.row_version != version {
            return Err(STALE);
        }
        let now = Utc::now();
        sqlx::query(
            "UPDATE execution_leases SET released_at=$2,row_version=row_version+1
             WHERE terminal_id=$1 AND released_at IS NULL AND expires_at<=$2",
        )
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let (leased, manages) = sqlx::query_as::<_,(bool,bool)>(
            "SELECT EXISTS(SELECT 1 FROM execution_leases
                WHERE terminal_id=$1 AND released_at IS NULL AND expires_at>$2),
                EXISTS(SELECT 1 FROM target_devices WHERE managing_terminal_id=$1 AND deleted_at IS NULL)",
        ).bind(id).bind(now).fetch_one(&mut *tx).await?;
        if leased {
            return Err(Error::Conflict(IN_USE.0, IN_USE.1));
        }
        if manages {
            return Err(Error::Conflict(HAS_TARGETS.0, HAS_TARGETS.1));
        }
        let changed = sqlx::query(
            "UPDATE terminals SET service_status='offline',acceptance_status='disabled',
                deleted_at=$3,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL",
        )
        .bind(id)
        .bind(version)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(CHANGED);
        }
        revoke_credential(&mut tx, id, now).await?;
        event(
            &mut tx,
            ("terminal.deleted.v1", "terminal.delete"),
            ("terminal", id),
            ("operator", None),
            correlation,
            now,
            json!({"terminal_id":id}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn verify_credential(&self, id: Uuid, authorization: &str) -> Result<String, Error> {
        let (_, secret) = bearer(authorization)
            .filter(|(owner, _)| *owner == id)
            .ok_or(INVALID_CREDENTIAL)?;
        let digest = sqlx::query_scalar::<_, String>(
            "SELECT secret_digest FROM terminal_credentials WHERE terminal_id=$1 AND revoked_at IS NULL",
        ).bind(id).fetch_optional(&self.pool).await?.ok_or(INVALID_CREDENTIAL)?;
        if !verify(secret, digest.clone())
            .await
            .map_err(|_| Error::Internal)?
        {
            return Err(INVALID_CREDENTIAL);
        }
        Ok(digest)
    }
}

async fn lock_terminal(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<Terminal>, Error> {
    sqlx::query("SELECT * FROM terminals WHERE id=$1 AND deleted_at IS NULL FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .as_ref()
        .map(Terminal::from_row)
        .transpose()
        .map_err(Error::from)
}

async fn lock_authenticated(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    digest: &str,
) -> Result<Terminal, Error> {
    let terminal = lock_terminal(tx, id).await?.ok_or(INVALID_CREDENTIAL)?;
    let active = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM terminal_credentials
           WHERE terminal_id=$1 AND revoked_at IS NULL AND secret_digest=$2)",
    )
    .bind(id)
    .bind(digest)
    .fetch_one(&mut **tx)
    .await?;
    if !active {
        return Err(INVALID_CREDENTIAL);
    }
    Ok(terminal)
}

async fn revoke_credential(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE terminal_credentials SET revoked_at=$2,row_version=row_version+1
                 WHERE terminal_id=$1 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn replace_credential(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    digest: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    revoke_credential(tx, id, now).await?;
    sqlx::query(
        "INSERT INTO terminal_credentials (id,terminal_id,secret_digest,row_version)
         VALUES (gen_random_uuid(),$1,$2,1)",
    )
    .bind(id)
    .bind(digest)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(crate) async fn event(
    tx: &mut Transaction<'_, Postgres>,
    event: (&str, &str),
    aggregate: (&str, Uuid),
    actor: (&str, Option<Uuid>),
    correlation: Uuid,
    now: DateTime<Utc>,
    payload: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH written AS (
           INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,
               correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
           VALUES (gen_random_uuid(),$1,1,$2,$3,$4,$5,$6,'pending',0,$5,1,'maa')
         )
         INSERT INTO audit_logs (id,actor_type,actor_id,action,target_type,target_id,
             correlation_id,details,owner_module)
         VALUES (gen_random_uuid(),$8,$9,$7,$2,$3,$4,$6,'maa')",
    ).bind(event.0).bind(aggregate.0).bind(aggregate.1).bind(correlation).bind(now).bind(payload)
        .bind(event.1).bind(actor.0).bind(actor.1).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn expire_heartbeats(
    pool: &PgPool,
    now: DateTime<Utc>,
    threshold: TimeDelta,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH due AS (
            SELECT id FROM terminals WHERE deleted_at IS NULL AND service_status='online'
              AND last_seen_at<=$1 ORDER BY last_seen_at,id LIMIT 100 FOR UPDATE SKIP LOCKED
         ), offline AS (
            UPDATE terminals t SET service_status='offline',row_version=t.row_version+1
              FROM due WHERE t.id=due.id RETURNING t.id,t.row_version
         )
         INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,
             correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
         SELECT gen_random_uuid(),'terminal.offline.v1',1,'terminal',id,gen_random_uuid(),$2,
             jsonb_build_object('reason','heartbeat_timeout','row_version',row_version),
             'pending',0,$2,1,'maa' FROM offline",
    ).bind(now-threshold).bind(now).execute(pool).await?;
    Ok(())
}

pub(crate) async fn run_health(
    pool: PgPool,
    threshold: TimeDelta,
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
    let mut ticks = interval(Duration::from_secs(5));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => break,
            _ = ticks.tick() => {}
        }
        if expire_heartbeats(&pool, Utc::now(), threshold)
            .await
            .is_err()
        {
            let _ = logs.try_send(LocalLog {
                occurred_at: Utc::now(),
                level: Level::Error,
                message: "terminal_heartbeat_expiry_retry".to_owned(),
            });
        }
    }
}
