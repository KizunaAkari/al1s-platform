use std::sync::Arc;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row, postgres::PgRow};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use super::Broker;
use crate::package::time;

const RENEW: TimeDelta = TimeDelta::minutes(5);

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/mqtt_session.rs"]
mod mqtt_session_contract;

#[derive(Clone)]
pub(crate) struct SessionConfig {
    host: String,
    port: u16,
    tls: bool,
    key: Arc<[u8]>,
    ttl: TimeDelta,
}

impl SessionConfig {
    pub(crate) fn new(
        host: String,
        port: u16,
        tls: bool,
        key: String,
        ttl_seconds: u32,
    ) -> Result<Self, &'static str> {
        if host.trim().is_empty()
            || port == 0
            || key.len() < 32
            || !(301..=86400).contains(&ttl_seconds)
        {
            return Err("invalid MQTT terminal session configuration");
        }
        Ok(Self {
            host: host.trim().to_owned(),
            port,
            tls,
            key: key.into_bytes().into(),
            ttl: TimeDelta::seconds(i64::from(ttl_seconds)),
        })
    }

    fn password(&self, terminal: Uuid, session: &Session) -> String {
        let value = format!(
            "al1s-terminal-mqtt-v1\n{}\n{terminal}\n{}\n{}\n{}\n{}\n{}\n{}",
            session.id,
            session.client,
            session.user,
            session.role,
            session.topic,
            time(session.issued.fixed_offset()),
            time(session.expires.fixed_offset())
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("MQTT HMAC key");
        mac.update(value.as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }
}

pub(crate) enum IssueError {
    Database(sqlx::Error),
    DigestMismatch,
    ProvisioningFailed,
    Changed,
}

impl From<sqlx::Error> for IssueError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

struct Session {
    id: Uuid,
    client: String,
    user: String,
    role: String,
    topic: String,
    digest: String,
    status: String,
    issued: DateTime<Utc>,
    expires: DateTime<Utc>,
    version: i32,
}

impl Session {
    fn from_row(row: PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            client: row.try_get("client_id")?,
            user: row.try_get("username")?,
            role: row.try_get("role_name")?,
            topic: row.try_get("topic")?,
            digest: row.try_get("password_digest")?,
            status: row.try_get("status")?,
            issued: row.try_get("issued_at")?,
            expires: row.try_get("expires_at")?,
            version: row.try_get("row_version")?,
        })
    }
}

#[derive(Serialize)]
pub(crate) struct Grant {
    session_id: Uuid,
    broker_host: String,
    broker_port: u16,
    tls_enabled: bool,
    client_id: String,
    username: String,
    password: String,
    topic: String,
    qos: u8,
    issued_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

pub(crate) async fn issue(
    pool: &PgPool,
    broker: &Broker,
    config: &SessionConfig,
    terminal: Uuid,
) -> Result<Grant, IssueError> {
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let mut hash = Sha256::new();
    hash.update(b"mqtt-session:");
    hash.update(terminal.as_bytes());
    let lock = i64::from_be_bytes(hash.finalize()[..8].try_into().expect("MQTT session lock"));
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock)
        .execute(&mut *tx)
        .await?;
    let existing = sqlx::query(
        "SELECT id,client_id,username,role_name,topic,password_digest,status,issued_at,expires_at,row_version
         FROM terminal_mqtt_sessions WHERE terminal_id=$1 AND status IN ('pending','active')
           AND expires_at>$2 ORDER BY issued_at DESC LIMIT 1",
    ).bind(terminal).bind(now+RENEW).fetch_optional(&mut *tx).await?;
    let session = if let Some(existing) = existing {
        Session::from_row(existing)?
    } else {
        let id = Uuid::new_v4();
        let mut draft = Session {
            id,
            client: format!("al1s-terminal-{}", id.simple()),
            user: format!("terminal-{}", id.simple()),
            role: format!("terminal-hints-{}", id.simple()),
            topic: format!("al1s/v1/terminals/{terminal}/hints"),
            digest: String::new(),
            status: "pending".to_owned(),
            issued: now,
            expires: now + config.ttl,
            version: 1,
        };
        draft.digest = digest(&config.password(terminal, &draft));
        sqlx::query(
            "INSERT INTO terminal_mqtt_sessions (id,terminal_id,client_id,username,role_name,topic,password_digest,
               status,issued_at,expires_at,row_version) VALUES ($1,$2,$3,$4,$5,$6,$7,'pending',$8,$9,1)",
        ).bind(id).bind(terminal).bind(&draft.client).bind(&draft.user).bind(&draft.role).bind(&draft.topic)
            .bind(&draft.digest).bind(draft.issued).bind(draft.expires).execute(&mut *tx).await?;
        draft
    };
    tx.commit().await?;
    let password = config.password(terminal, &session);
    if !bool::from(
        digest(&password)
            .as_bytes()
            .ct_eq(session.digest.as_bytes()),
    ) {
        return Err(IssueError::DigestMismatch);
    }
    let credentials = (session.user.clone(), password);
    broker
        .subscribe_terminal(&credentials, &session.client, &session.role, &session.topic)
        .await
        .map_err(|_| IssueError::ProvisioningFailed)?;
    if session.status == "pending" {
        let changed = sqlx::query(
            "UPDATE terminal_mqtt_sessions SET status='active',configured_at=$3,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND status='pending'",
        ).bind(session.id).bind(session.version).bind(Utc::now()).execute(pool).await?;
        if changed.rows_affected() != 1
            && sqlx::query_scalar::<_, String>(
                "SELECT status FROM terminal_mqtt_sessions WHERE id=$1",
            )
            .bind(session.id)
            .fetch_optional(pool)
            .await?
            .as_deref()
                != Some("active")
        {
            return Err(IssueError::Changed);
        }
    }
    Ok(Grant {
        session_id: session.id,
        broker_host: config.host.clone(),
        broker_port: config.port,
        tls_enabled: config.tls,
        client_id: session.client,
        username: credentials.0,
        password: credentials.1,
        topic: session.topic,
        qos: 1,
        issued_at: session.issued,
        expires_at: session.expires,
    })
}

fn digest(password: &str) -> String {
    format!("{:x}", Sha256::digest(password.as_bytes()))
}
