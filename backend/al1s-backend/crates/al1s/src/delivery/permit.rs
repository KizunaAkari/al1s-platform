use std::sync::Arc;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::package::time;

const FIELDS: &str = "id, attempt_id, package_id, execution_id, terminal_id, target_device_id,
  package_hash, permit_version, token_digest, status, issued_at, expires_at, row_version";

#[derive(Clone)]
pub(crate) struct PermitSigner {
    key: Arc<[u8]>,
    pub(super) ttl: TimeDelta,
}

impl PermitSigner {
    pub(crate) fn new(key: String, ttl_seconds: u32) -> Result<Self, &'static str> {
        if key.len() < 32 || ttl_seconds == 0 {
            return Err("invalid offline permit signing configuration");
        }
        Ok(Self {
            key: key.into_bytes().into(),
            ttl: TimeDelta::seconds(i64::from(ttl_seconds)),
        })
    }

    fn token(&self, permit: &Permit) -> String {
        let canonical = [
            "al1s-offline-start-v1".to_owned(),
            permit.id.to_string(),
            permit.version.to_string(),
            permit.attempt.to_string(),
            permit.package.to_string(),
            permit.execution.to_string(),
            permit.terminal.to_string(),
            permit.target.map_or("-".to_owned(), |id| id.to_string()),
            permit.hash.clone(),
            time(permit.issued_at.fixed_offset()),
            time(permit.expires_at.fixed_offset()),
        ]
        .join("\n");
        let mut signature = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC key");
        signature.update(canonical.as_bytes());
        let encoded = URL_SAFE_NO_PAD.encode(signature.finalize().into_bytes());
        format!("v1.{}.{encoded}", permit.id)
    }

    pub(super) fn grant(&self, permit: &Permit) -> Grant {
        Grant {
            permit_id: permit.id,
            permit_version: permit.version,
            token: self.token(permit),
            issued_at: permit.issued_at,
            expires_at: permit.expires_at,
        }
    }

    pub(super) fn verify(&self, permit: &Permit, token: &str) -> bool {
        let expected = self.token(permit);
        let received_digest = digest(token);
        bool::from(
            expected.as_bytes().ct_eq(token.as_bytes())
                & permit.digest.as_bytes().ct_eq(received_digest.as_bytes()),
        )
    }
}

fn digest(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

pub(super) struct Permit {
    pub id: Uuid,
    pub attempt: Uuid,
    pub package: Uuid,
    pub execution: Uuid,
    pub terminal: Uuid,
    pub target: Option<Uuid>,
    pub hash: String,
    pub version: i32,
    pub digest: String,
    pub status: String,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub row_version: i32,
}

impl Permit {
    fn from_row(row: PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            attempt: row.try_get("attempt_id")?,
            package: row.try_get("package_id")?,
            execution: row.try_get("execution_id")?,
            terminal: row.try_get("terminal_id")?,
            target: row.try_get("target_device_id")?,
            hash: row.try_get("package_hash")?,
            version: row.try_get("permit_version")?,
            digest: row.try_get("token_digest")?,
            status: row.try_get("status")?,
            issued_at: row.try_get("issued_at")?,
            expires_at: row.try_get("expires_at")?,
            row_version: row.try_get("row_version")?,
        })
    }
}

#[derive(Serialize)]
pub(super) struct Grant {
    permit_id: Uuid,
    permit_version: i32,
    token: String,
    issued_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

pub(super) async fn existing(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
) -> Result<Option<Permit>, sqlx::Error> {
    let query =
        format!("SELECT {FIELDS} FROM offline_start_permits WHERE attempt_id = $1 FOR UPDATE");
    sqlx::query(&query)
        .bind(attempt)
        .fetch_optional(&mut **tx)
        .await?
        .map(Permit::from_row)
        .transpose()
}

pub(super) async fn issue(
    tx: &mut Transaction<'_, Postgres>,
    signer: &PermitSigner,
    permit: &Permit,
) -> Result<Grant, sqlx::Error> {
    let grant = signer.grant(permit);
    sqlx::query(
        "INSERT INTO offline_start_permits (id,attempt_id,package_id,execution_id,terminal_id,target_device_id,
           package_hash,permit_version,token_digest,status,issued_at,expires_at,row_version)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'issued',$10,$11,1)",
    ).bind(permit.id).bind(permit.attempt).bind(permit.package).bind(permit.execution)
        .bind(permit.terminal).bind(permit.target).bind(&permit.hash).bind(permit.version)
        .bind(digest(&grant.token)).bind(permit.issued_at).bind(permit.expires_at).execute(&mut **tx).await?;
    Ok(grant)
}
