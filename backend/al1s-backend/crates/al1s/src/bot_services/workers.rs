use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{DISABLED, Error, MISSING, STALE, event, history, version};
use crate::credentials;

const INVALID_GRANT: Error = Error::Unauthorized(
    "invalid_bot_registration_code",
    "Registration code is invalid",
);
const USED_GRANT: Error = Error::Conflict(
    "bot_registration_code_consumed",
    "Registration code has already been used",
);
const EXPIRED_GRANT: Error = Error::Conflict(
    "bot_registration_code_expired",
    "Registration code has expired",
);
const UNKNOWN_WORKER: Error =
    Error::Conflict("bot_worker_not_registered", "Bot worker is not registered");
const AUTH: Error =
    Error::Unauthorized("invalid_bot_credential", "Bot worker authentication failed");

pub(crate) async fn grant(
    pool: &PgPool,
    service: Uuid,
    seconds: u32,
    correlation: Uuid,
) -> Result<Value, Error> {
    let (secret, digest) = credentials::new_secret()
        .await
        .map_err(|_| Error::Incomplete)?;
    let id = Uuid::new_v4();
    let now = Utc::now();
    let expires = now + TimeDelta::seconds(i64::from(seconds));
    let mut tx = pool.begin().await?;
    let enabled = sqlx::query_scalar::<_, bool>(
        "SELECT enabled FROM bot_services WHERE id=$1 AND deleted_at IS NULL FOR SHARE",
    )
    .bind(service)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(MISSING)?;
    if !enabled {
        return Err(DISABLED);
    }
    sqlx::query("INSERT INTO bot_registration_grants (id,service_id,secret_digest,expires_at,row_version) VALUES($1,$2,$3,$4,1)")
        .bind(id).bind(service).bind(digest).bind(expires).execute(&mut *tx).await?;
    event(
        &mut tx,
        "bot.registration_grant.created.v1",
        "bot_registration_grant",
        id,
        correlation,
        now,
        json!({"grant_id":id,"service_id":service}),
    )
    .await?;
    tx.commit().await?;
    Ok(json!({"grant_id":id,"registration_code":format!("{id}.{secret}"),"expires_at":expires}))
}

pub(crate) async fn register(pool: &PgPool, code: &str, correlation: Uuid) -> Result<Value, Error> {
    let (grant, secret) = credentials::parse(code).ok_or(INVALID_GRANT)?;
    let (digest, used, expires) = sqlx::query_as::<_, (String, bool, DateTime<Utc>)>(
        "SELECT secret_digest,consumed_at IS NOT NULL,expires_at
        FROM bot_registration_grants WHERE id=$1",
    )
    .bind(grant)
    .fetch_optional(pool)
    .await?
    .ok_or(INVALID_GRANT)?;
    if !credentials::verify(secret, digest.clone())
        .await
        .map_err(|_| Error::Incomplete)?
    {
        return Err(INVALID_GRANT);
    }
    if used {
        return Err(USED_GRANT);
    }
    if expires <= Utc::now() {
        return Err(EXPIRED_GRANT);
    }
    let (secret, new_digest) = credentials::new_secret()
        .await
        .map_err(|_| Error::Incomplete)?;
    let mut tx = pool.begin().await?;
    let (service, version, used, expires) = sqlx::query_as::<_, (Uuid, i32, bool, DateTime<Utc>)>(
        "SELECT service_id,row_version,consumed_at IS NOT NULL,expires_at
        FROM bot_registration_grants WHERE id=$1 AND secret_digest=$2 FOR UPDATE",
    )
    .bind(grant)
    .bind(digest)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(INVALID_GRANT)?;
    if used {
        return Err(USED_GRANT);
    }
    let now = Utc::now();
    if expires <= now {
        return Err(EXPIRED_GRANT);
    }
    let enabled = sqlx::query_scalar::<_, bool>(
        "SELECT enabled FROM bot_services WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(service)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(MISSING)?;
    if !enabled {
        return Err(DISABLED);
    }
    let identity = Uuid::new_v4();
    let inserted=sqlx::query("INSERT INTO bot_worker_identities (id,service_id,credential_digest,credential_version,enabled,created_at)
        VALUES($1,$2,$3,1,true,$4) ON CONFLICT (service_id) DO NOTHING")
        .bind(identity).bind(service).bind(new_digest).bind(now).execute(&mut *tx).await?.rows_affected();
    if inserted == 0 {
        return Err(Error::Conflict(
            "bot_worker_already_registered",
            "This Bot service already has a worker identity",
        ));
    }
    let consumed=sqlx::query("UPDATE bot_registration_grants SET consumed_at=$3,consumed_by_identity_id=$4,row_version=row_version+1
        WHERE id=$1 AND row_version=$2 AND consumed_at IS NULL")
        .bind(grant).bind(version).bind(now).bind(identity).execute(&mut *tx).await?.rows_affected();
    if consumed != 1 {
        return Err(USED_GRANT);
    }
    event(
        &mut tx,
        "bot.worker.registered.v1",
        "bot_service",
        service,
        correlation,
        now,
        json!({"service_id":service,"identity_id":identity}),
    )
    .await?;
    tx.commit().await?;
    Ok(
        json!({"identity_id":identity,"service_id":service,"credential":format!("{identity}.{secret}")}),
    )
}

pub(crate) async fn rotate(
    pool: &PgPool,
    service: Uuid,
    expected: i128,
    correlation: Uuid,
) -> Result<(Value, i32), Error> {
    let (secret, digest) = credentials::new_secret()
        .await
        .map_err(|_| Error::Incomplete)?;
    let mut tx = pool.begin().await?;
    let before = version(&mut tx, service, expected).await?;
    let now = Utc::now();
    let (identity,credential_version)=sqlx::query_as::<_,(Uuid,i32)>("UPDATE bot_worker_identities
        SET credential_digest=$2,credential_version=credential_version+1,enabled=true,rotated_at=$3 WHERE service_id=$1
        RETURNING id,credential_version").bind(service).bind(digest).bind(now).fetch_optional(&mut *tx).await?.ok_or(UNKNOWN_WORKER)?;
    let version=sqlx::query_scalar::<_,i32>("UPDATE bot_services SET row_version=row_version+1,updated_at=$3 WHERE id=$1 AND row_version=$2 RETURNING row_version")
        .bind(service).bind(before).bind(now).fetch_optional(&mut *tx).await?.ok_or(STALE)?;
    event(
        &mut tx,
        "bot.worker.credential_rotated.v1",
        "bot_service",
        service,
        correlation,
        now,
        json!({"service_id":service,"credential_version":credential_version}),
    )
    .await?;
    tx.commit().await?;
    Ok((
        json!({"identity_id":identity,"service_id":service,"credential":format!("{identity}.{secret}")}),
        version,
    ))
}

pub(crate) struct Worker {
    pub(super) identity: Uuid,
    pub service: Uuid,
    pub kind: String,
    credential_version: i32,
}

pub(crate) async fn authenticate(
    pool: &PgPool,
    identity: Uuid,
    secret: &str,
) -> Result<Option<Worker>, sqlx::Error> {
    let row = sqlx::query_as::<_, (Uuid, String, String, i32)>(
        "SELECT w.service_id,b.kind,w.credential_digest,w.credential_version
        FROM bot_worker_identities w JOIN bot_services b ON b.id=w.service_id
        WHERE w.id=$1 AND w.enabled AND b.enabled AND b.deleted_at IS NULL",
    )
    .bind(identity)
    .fetch_optional(pool)
    .await?;
    let Some((service, kind, digest, credential_version)) = row else {
        return Ok(None);
    };
    Ok(credentials::verify(secret, digest)
        .await?
        .then_some(Worker {
            identity,
            service,
            kind,
            credential_version,
        }))
}

pub(super) async fn authorized(pool: &PgPool, authorization: &str) -> Result<Worker, Error> {
    let (identity, secret) = credentials::bearer(authorization).ok_or(AUTH)?;
    authenticate(pool, identity, secret).await?.ok_or(AUTH)
}

pub(super) async fn lock(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker: &Worker,
    service_update: bool,
) -> Result<(), Error> {
    let mode = if service_update { "UPDATE" } else { "SHARE" };
    let sql = format!(
        "SELECT id FROM bot_services WHERE id=$1 AND enabled AND deleted_at IS NULL FOR {mode}"
    );
    sqlx::query_scalar::<_, Uuid>(&sql)
        .bind(worker.service)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(AUTH)?;
    sqlx::query_scalar::<_,Uuid>("SELECT id FROM bot_worker_identities WHERE id=$1 AND service_id=$2 AND credential_version=$3
        AND enabled FOR UPDATE").bind(worker.identity).bind(worker.service).bind(worker.credential_version)
        .fetch_optional(&mut **tx).await?.ok_or(AUTH)?;
    Ok(())
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Health {
    Healthy,
    Degraded,
    Unhealthy,
}

impl Health {
    fn name(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Unhealthy => "unhealthy",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Heartbeat {
    receipt_event_id: Uuid,
    config_version_id: Option<Uuid>,
    status: Health,
    #[serde(default)]
    diagnostics: Map<String, Value>,
}

fn sensitive(value: &Value) -> bool {
    const MARKERS: [&str; 8] = [
        "apikey",
        "accesskey",
        "authorization",
        "credential",
        "password",
        "privatekey",
        "secret",
        "token",
    ];
    match value {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            let folded: String = crate::unicode::casefold(key)
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            MARKERS.iter().any(|marker| folded.contains(marker)) || sensitive(value)
        }),
        Value::Array(items) => items.iter().any(sensitive),
        _ => false,
    }
}

pub(super) fn validate_settings(settings: &Value) -> Result<(), Error> {
    if al1s_maa::canonical_json(settings).len() > 32_768 {
        return Err(Error::Invalid(
            "bot_settings_too_large",
            "Bot settings exceed 32 KiB",
        ));
    }
    if sensitive(settings) {
        return Err(Error::Invalid(
            "bot_secret_in_settings",
            "Secrets must be supplied through the dedicated secret field",
        ));
    }
    Ok(())
}

pub(crate) async fn heartbeat(
    pool: &PgPool,
    authorization: &str,
    body: Heartbeat,
) -> Result<Value, Error> {
    credentials::bearer(authorization).ok_or(AUTH)?;
    let fields = body.diagnostics.len();
    let diagnostics = Value::Object(body.diagnostics);
    validate_settings(&diagnostics)?;
    if fields > 50 {
        return Err(Error::Invalid(
            "bot_diagnostics_too_large",
            "Bot diagnostics has too many fields",
        ));
    }
    let worker = authorized(pool, authorization).await?;
    let mut tx = pool.begin().await?;
    lock(&mut tx, &worker, false).await?;
    if let Some((owner, existing)) = history::health_receipt(&mut tx, body.receipt_event_id).await?
    {
        if owner != worker.service {
            return Err(Error::Conflict(
                "bot_health_receipt_conflict",
                "Health receipt belongs to another service",
            ));
        }
        tx.commit().await?;
        return Ok(existing);
    }
    if let Some(config) = body.config_version_id {
        let known = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM bot_config_versions WHERE id=$1 AND service_id=$2)",
        )
        .bind(config)
        .bind(worker.service)
        .fetch_one(&mut *tx)
        .await?;
        if !known {
            return Err(Error::Invalid(
                "bot_health_config_mismatch",
                "Health config does not belong to service",
            ));
        }
    }
    let now = Utc::now();
    let sql=format!("INSERT INTO bot_health_reports AS h (id,receipt_event_id,service_id,identity_id,config_version_id,status,diagnostics,reported_at)
        VALUES(gen_random_uuid(),$1,$2,$3,$4,$5,$6,$7) ON CONFLICT (receipt_event_id) DO NOTHING RETURNING {}",history::HEALTH);
    let inserted = sqlx::query_scalar::<_, Value>(&sql)
        .bind(body.receipt_event_id)
        .bind(worker.service)
        .bind(worker.identity)
        .bind(body.config_version_id)
        .bind(body.status.name())
        .bind(diagnostics)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    let result = if let Some(value) = inserted {
        sqlx::query("UPDATE bot_worker_identities SET last_seen_at=$2 WHERE id=$1")
            .bind(worker.identity)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        value
    } else {
        let (owner, value) = history::health_receipt(&mut tx, body.receipt_event_id)
            .await?
            .ok_or(Error::Conflict(
                "bot_health_receipt_conflict",
                "Health receipt could not be resolved",
            ))?;
        if owner != worker.service {
            return Err(Error::Conflict(
                "bot_health_receipt_conflict",
                "Health receipt belongs to another service",
            ));
        }
        value
    };
    tx.commit().await?;
    Ok(result)
}
