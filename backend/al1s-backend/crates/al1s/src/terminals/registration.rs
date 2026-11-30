use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use super::{CHANGED, Error, Kind, Store, Terminal, event, new_secret, replace_credential, verify};

const INVALID_CODE: Error =
    Error::Authentication("invalid_registration_code", "Registration code is invalid");
const CONSUMED: Error = Error::Conflict(
    "registration_code_consumed",
    "Registration code has already been used",
);
const UNKNOWN_TARGET: Error = Error::Missing("target_device_not_found", "Target Device not found");

#[derive(Deserialize)]
pub(crate) struct GrantRequest {
    allowed_terminal_type: Option<Kind>,
    target_device_id: Option<Uuid>,
    #[serde(default = "default_ttl")]
    pub ttl_seconds: i32,
}

fn default_ttl() -> i32 {
    900
}

#[derive(Serialize)]
pub(crate) struct IssuedGrant {
    grant_id: Uuid,
    registration_code: String,
    expires_at: DateTime<Utc>,
    target_device_id: Option<Uuid>,
}

#[derive(Deserialize)]
pub(crate) struct Registration {
    pub registration_code: String,
    installation_id: Uuid,
    terminal_type: Kind,
    pub display_name: String,
    pub agent_version: String,
}

#[derive(Serialize)]
pub(crate) struct Registered {
    terminal: Terminal,
    credential: String,
    target_device: Option<Target>,
}

#[derive(Serialize)]
struct Target {
    device_id: Uuid,
    display_name: String,
    mode: String,
    managing_terminal_id: Option<Uuid>,
    #[serde(skip)]
    version: i32,
}

impl Target {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            device_id: row.try_get("id")?,
            display_name: row.try_get("display_name")?,
            mode: row.try_get("mode")?,
            managing_terminal_id: row.try_get("managing_terminal_id")?,
            version: row.try_get("row_version")?,
        })
    }
}

impl Store {
    pub(crate) async fn issue_grant(
        &self,
        input: GrantRequest,
        correlation: Uuid,
    ) -> Result<IssuedGrant, Error> {
        if input.target_device_id.is_some() && input.allowed_terminal_type != Some(Kind::Android) {
            return Err(Error::Invalid(
                "android_target_grant_requires_android",
                "A target-bound registration grant must only allow Android terminals",
            ));
        }
        let now = Utc::now();
        let expires = now + TimeDelta::seconds(i64::from(input.ttl_seconds));
        let grant = Uuid::new_v4();
        let (secret, digest) = new_secret().await.map_err(|_| Error::Internal)?;
        let target = input.target_device_id;
        let kind = input.allowed_terminal_type.map(Kind::as_str);
        let mut tx = self.pool.begin().await?;
        if let Some(target) = target {
            lock_target(&mut tx, target).await?.ok_or(UNKNOWN_TARGET)?;
        }
        sqlx::query(
            "INSERT INTO terminal_registration_grants (
                id,secret_digest,allowed_terminal_type,target_device_id,expires_at,row_version)
             VALUES ($1,$2,$3,$4,$5,1)",
        )
        .bind(grant)
        .bind(digest)
        .bind(kind)
        .bind(target)
        .bind(expires)
        .execute(&mut *tx)
        .await?;
        event(
            &mut tx,
            (
                "terminal.registration_grant_created.v1",
                "terminal.registration_grant.create",
            ),
            ("terminal_registration_grant", grant),
            ("operator", None),
            correlation,
            now,
            json!({"grant_id":grant,"allowed_terminal_type":kind,"target_device_id":target,
                "expires_at":expires.to_rfc3339_opts(if expires.timestamp_subsec_micros() == 0 {
                    SecondsFormat::Secs
                } else {
                    SecondsFormat::Micros
                },false)}),
        )
        .await?;
        tx.commit().await?;
        Ok(IssuedGrant {
            grant_id: grant,
            registration_code: format!("{grant}.{secret}"),
            expires_at: expires,
            target_device_id: target,
        })
    }

    pub(crate) async fn register(
        &self,
        input: Registration,
        correlation: Uuid,
    ) -> Result<Registered, Error> {
        match self.consume_grant(input, correlation).await {
            Err(Error::Database(error))
                if error
                    .as_database_error()
                    .and_then(|cause| cause.code())
                    .is_some_and(|code| code.starts_with("23")) =>
            {
                Err(Error::Conflict(
                    "terminal_registration_conflict",
                    "Terminal registration conflicted",
                ))
            }
            result => result,
        }
    }

    async fn consume_grant(
        &self,
        input: Registration,
        correlation: Uuid,
    ) -> Result<Registered, Error> {
        let (grant, secret) = crate::credentials::parse(&input.registration_code).ok_or(
            Error::Invalid("invalid_registration_code", "Credential format is invalid"),
        )?;
        let proof = sqlx::query_scalar::<_, String>(
            "SELECT secret_digest FROM terminal_registration_grants WHERE id=$1",
        )
        .bind(grant)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(INVALID_CODE)?;
        if !verify(secret, proof.clone())
            .await
            .map_err(|_| Error::Internal)?
        {
            return Err(INVALID_CODE);
        }
        let (credential, digest) = new_secret().await.map_err(|_| Error::Internal)?;
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT secret_digest, allowed_terminal_type, target_device_id, consumed_at,expires_at,row_version
             FROM terminal_registration_grants WHERE id=$1 FOR UPDATE",
        ).bind(grant).fetch_optional(&mut *tx).await?.ok_or(INVALID_CODE)?;
        if row.try_get::<&str, _>("secret_digest")? != proof {
            return Err(INVALID_CODE);
        }
        if row
            .try_get::<Option<DateTime<Utc>>, _>("consumed_at")?
            .is_some()
        {
            return Err(CONSUMED);
        }
        let now = Utc::now();
        if row.try_get::<DateTime<Utc>, _>("expires_at")? <= now {
            return Err(Error::Authentication(
                "expired_registration_code",
                "Registration code has expired",
            ));
        }
        let kind = input.terminal_type.as_str();
        if row
            .try_get::<Option<&str>, _>("allowed_terminal_type")?
            .is_some_and(|allowed| allowed != kind)
        {
            return Err(Error::Conflict(
                "registration_terminal_type_mismatch",
                "Registration code does not allow this terminal type",
            ));
        }
        let terminal = register_terminal(&mut tx, &input, now).await?;
        let terminal_id = terminal.terminal_id;
        let target = if input.terminal_type == Kind::Android {
            Some(
                enroll_target(
                    &mut tx,
                    row.try_get("target_device_id")?,
                    terminal_id,
                    &input,
                    now,
                    correlation,
                )
                .await?,
            )
        } else {
            None
        };
        replace_credential(&mut tx, terminal_id, &digest, now).await?;
        let changed = sqlx::query(
            "UPDATE terminal_registration_grants
             SET consumed_at=$3,consumed_by_terminal_id=$4,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND consumed_at IS NULL",
        )
        .bind(grant)
        .bind(row.try_get::<i32, _>("row_version")?)
        .bind(now)
        .bind(terminal_id)
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(CONSUMED);
        }
        event(&mut tx,("terminal.registered.v1","terminal.register"),("terminal",terminal_id),
            ("terminal_registration",Some(terminal_id)),correlation,now,
            json!({"terminal_id":terminal_id,"terminal_type":kind,
                "target_device_id":target.as_ref().map(|target| target.device_id),"row_version":terminal.row_version}),
        ).await?;
        tx.commit().await?;
        Ok(Registered {
            terminal,
            credential: format!("{terminal_id}.{credential}"),
            target_device: target,
        })
    }
}

async fn register_terminal(
    tx: &mut Transaction<'_, Postgres>,
    input: &Registration,
    now: DateTime<Utc>,
) -> Result<Terminal, Error> {
    let existing = sqlx::query_as::<_,(Uuid,String,i32)>(
        "SELECT id,terminal_type,row_version FROM terminals WHERE installation_id=$1 AND deleted_at IS NULL FOR UPDATE",
    ).bind(input.installation_id).fetch_optional(&mut **tx).await?;
    let row = if let Some((id, kind, version)) = existing {
        if kind != input.terminal_type.as_str() {
            return Err(Error::Conflict(
                "installation_terminal_type_mismatch",
                "Installation is already registered as another terminal type",
            ));
        }
        sqlx::query(
            "UPDATE terminals SET display_name=CASE WHEN name_is_custom THEN display_name ELSE $3 END,
                agent_version=$4,service_status='online',last_seen_at=$5,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL RETURNING *",
        ).bind(id).bind(version).bind(&input.display_name).bind(&input.agent_version).bind(now)
            .fetch_optional(&mut **tx).await?.ok_or(CHANGED)?
    } else {
        sqlx::query(
            "INSERT INTO terminals (id,installation_id,terminal_type,display_name,agent_version,
                 service_status,acceptance_status,last_seen_at,row_version)
             VALUES (gen_random_uuid(),$1,$2,$3,$4,'online','accepting',$5,1) RETURNING *",
        )
        .bind(input.installation_id)
        .bind(input.terminal_type.as_str())
        .bind(&input.display_name)
        .bind(&input.agent_version)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?
    };
    Ok(Terminal::from_row(&row)?)
}

async fn lock_target(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<Target>, Error> {
    let row = sqlx::query(
        "SELECT id,display_name,mode,managing_terminal_id,row_version
         FROM target_devices WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(Target::from_row).transpose()?)
}

async fn enroll_target(
    tx: &mut Transaction<'_, Postgres>,
    requested: Option<Uuid>,
    terminal: Uuid,
    input: &Registration,
    now: DateTime<Utc>,
    correlation: Uuid,
) -> Result<Target, Error> {
    let requested = match requested {
        Some(id) => Some(lock_target(tx, id).await?.ok_or(UNKNOWN_TARGET)?),
        None => None,
    };
    let (digest, hint) = crate::target_devices::protected_identifier(
        "apk_installation",
        &input.installation_id.to_string(),
    )?;
    let identifier = sqlx::query_as::<_,(Uuid,Uuid,Option<Uuid>,i32)>(
        "SELECT id,source_terminal_id,target_device_id,row_version
         FROM target_device_identifiers WHERE source_type='apk_installation' AND identifier_digest=$1
            AND deleted_at IS NULL FOR UPDATE",
    ).bind(&digest).fetch_optional(&mut **tx).await?;
    if identifier.is_some_and(|(_, owner, _, _)| owner != terminal) {
        return Err(Error::Conflict(
            "android_installation_terminal_conflict",
            "Android installation is already owned by another terminal",
        ));
    }
    let bound_id = identifier.and_then(|row| row.2);
    let mut target =
        match (requested, bound_id) {
            (Some(target), Some(id)) if target.device_id != id => {
                return Err(Error::Conflict(
                    "android_installation_target_conflict",
                    "Android installation is already bound to another target device",
                ));
            }
            (Some(target), _) => target,
            (None, Some(id)) => lock_target(tx, id).await?.ok_or(Error::Conflict(
                "android_installation_target_missing",
                "Android installation is bound to a deleted target device",
            ))?,
            (None, None) => {
                let row = sqlx::query(
                "INSERT INTO target_devices (id,display_name,platform,mode,row_version,updated_at)
                 VALUES (gen_random_uuid(),$1,'android','unassigned',1,$2) RETURNING *",
            ).bind(&input.display_name).bind(now).fetch_one(&mut **tx).await?;
                Target::from_row(&row)?
            }
        };
    let target_id = target.device_id;
    let installation = sqlx::query_scalar::<_,Uuid>(
        "SELECT id FROM target_device_identifiers
         WHERE source_type='apk_installation' AND target_device_id=$1 AND deleted_at IS NULL FOR UPDATE",
    ).bind(target_id).fetch_optional(&mut **tx).await?;
    if installation.is_some() && installation != identifier.map(|row| row.0) {
        return Err(Error::Conflict(
            "android_target_installation_conflict",
            "Target device is already bound to another Android installation",
        ));
    }
    let (identifier_id, already_bound, version) = match identifier {
        Some((id, _, target, version)) => (id, target.is_some(), version),
        None => {
            let id = sqlx::query_scalar::<_,Uuid>(
                "INSERT INTO target_device_identifiers (id,source_terminal_id,source_type,identifier_digest,
                   display_hint,row_version) VALUES (gen_random_uuid(),$1,'apk_installation',$2,$3,1) RETURNING id",
            ).bind(terminal).bind(digest).bind(hint).fetch_one(&mut **tx).await?;
            (id, false, 1)
        }
    };
    if !already_bound {
        let bound = sqlx::query(
            "UPDATE target_device_identifiers SET target_device_id=$3,bound_at=$4,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND target_device_id IS NULL AND deleted_at IS NULL",
        ).bind(identifier_id).bind(version).bind(target_id).bind(now).execute(&mut **tx).await?;
        if bound.rows_affected() != 1 {
            return Err(Error::Conflict(
                "stale_device_identifier",
                "Android installation binding changed concurrently",
            ));
        }
    }
    if target.mode == "unassigned" {
        target = activate_target(tx, target, terminal, now).await?;
    } else if target.mode == "standalone" && target.managing_terminal_id != Some(terminal) {
        return Err(Error::Conflict(
            "android_target_manager_conflict",
            "Target device is managed by another Android terminal",
        ));
    }
    event(tx,("android_terminal.target_bound.v1","android_terminal.target.bind"),("target_device",target_id),
        ("terminal_registration",Some(terminal)),correlation,now,
        json!({"device_id":target_id,"terminal_id":terminal,"identifier_id":identifier_id,"mode":target.mode}),
    ).await?;
    Ok(target)
}

async fn activate_target(
    tx: &mut Transaction<'_, Postgres>,
    target: Target,
    terminal: Uuid,
    now: DateTime<Utc>,
) -> Result<Target, Error> {
    let id = target.device_id;
    sqlx::query(
        "UPDATE execution_leases SET released_at=$2,row_version=row_version+1
         WHERE target_device_id=$1 AND released_at IS NULL AND expires_at<=$2",
    )
    .bind(id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    let busy = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM execution_leases
           WHERE target_device_id=$1 AND released_at IS NULL AND expires_at>$2)",
    )
    .bind(id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    if busy {
        return Err(Error::Conflict(
            "target_device_in_use",
            "Target device has an active lease",
        ));
    }
    let row = sqlx::query(
        "UPDATE target_devices SET mode='standalone',managing_terminal_id=$3,updated_at=$4,row_version=row_version+1
         WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL AND NOT EXISTS(
           SELECT 1 FROM interactive_sessions WHERE device_id=$1 AND status IN ('pending','active','closing')
         ) RETURNING *",
    ).bind(id).bind(target.version).bind(terminal).bind(now).fetch_optional(&mut **tx).await?
        .ok_or(Error::Conflict("stale_target_device","Target device changed concurrently"))?;
    Ok(Target::from_row(&row)?)
}
