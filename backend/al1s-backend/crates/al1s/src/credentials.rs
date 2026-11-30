use base64::{
    Engine,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use serde::Serialize;
use sqlx::PgPool;
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use uuid::Uuid;

static VERIFICATION_SLOTS: Semaphore = Semaphore::const_new(4);

pub fn parse(credential: &str) -> Option<(Uuid, &str)> {
    let (identity, secret) = credential.split_once('.')?;
    if secret.is_empty() {
        return None;
    }
    Some((identity.parse().ok()?, secret))
}

pub(crate) fn bearer(authorization: &str) -> Option<(Uuid, &str)> {
    let (scheme, credential) = authorization.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    parse(credential)
}

#[derive(Serialize)]
pub(crate) struct Identity {
    pub terminal_id: Uuid,
    pub row_version: i32,
    pub acceptance_status: String,
}

pub(crate) async fn authenticated_identity(
    pool: &PgPool,
    authorization: &str,
) -> Result<Option<Identity>, sqlx::Error> {
    let Some((terminal_id, secret)) = bearer(authorization) else {
        return Ok(None);
    };
    let row = sqlx::query_as::<_, (String, i32, String)>(
        "SELECT c.secret_digest, t.row_version, t.acceptance_status FROM terminal_credentials c
         JOIN terminals t ON t.id=c.terminal_id AND t.deleted_at IS NULL
         WHERE c.terminal_id=$1 AND c.revoked_at IS NULL",
    )
    .bind(terminal_id)
    .fetch_optional(pool)
    .await?;
    let Some((digest, row_version, acceptance_status)) = row else {
        return Ok(None);
    };
    let valid = verify(secret, digest).await?;
    Ok(valid.then_some(Identity {
        terminal_id,
        row_version,
        acceptance_status,
    }))
}

pub(crate) async fn new_secret() -> std::io::Result<(String, String)> {
    let slot = VERIFICATION_SLOTS
        .acquire()
        .await
        .map_err(std::io::Error::other)?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let mut salt = [0; 16];
        let mut random = [0; 32];
        getrandom::fill(&mut salt).map_err(std::io::Error::other)?;
        getrandom::fill(&mut random).map_err(std::io::Error::other)?;
        let secret = URL_SAFE_NO_PAD.encode(random);
        let mut derived = [0; 32];
        scrypt::scrypt(secret.as_bytes(), &salt, &parameters(), &mut derived)
            .map_err(|_| std::io::Error::other("invalid scrypt output length"))?;
        let digest = format!(
            "scrypt$16384$8$1${}${}",
            URL_SAFE.encode(salt),
            URL_SAFE.encode(derived)
        );
        Ok((secret, digest))
    })
    .await
    .map_err(std::io::Error::other)?
}

pub async fn verify(secret: &str, digest: String) -> std::io::Result<bool> {
    let slot = VERIFICATION_SLOTS
        .acquire()
        .await
        .map_err(std::io::Error::other)?;
    let secret = secret.to_owned();
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        verify_secret(&secret, &digest)
    })
    .await
    .map_err(std::io::Error::other)
}

pub(crate) fn verify_secret(secret: &str, encoded: &str) -> bool {
    let Some(encoded) = encoded.strip_prefix("scrypt$16384$8$1$") else {
        return false;
    };
    let Some((salt, expected)) = encoded.split_once('$') else {
        return false;
    };
    let mut salt_bytes = [0; 16];
    let mut expected_bytes = [0; 32];
    if URL_SAFE.decode_slice(salt, &mut salt_bytes).ok() != Some(salt_bytes.len())
        || URL_SAFE.decode_slice(expected, &mut expected_bytes).ok() != Some(expected_bytes.len())
    {
        return false;
    }
    let mut actual = [0; 32];
    scrypt::scrypt(secret.as_bytes(), &salt_bytes, &parameters(), &mut actual).is_ok()
        && bool::from(actual.ct_eq(&expected_bytes))
}

fn parameters() -> scrypt::Params {
    scrypt::Params::new(14, 8, 1, 32).expect("stored scrypt format")
}
