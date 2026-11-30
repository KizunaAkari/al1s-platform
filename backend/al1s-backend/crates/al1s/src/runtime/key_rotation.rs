use std::time::Duration;

use sqlx::{Connection, PgConnection, PgPool};
use tokio::sync::Mutex;
use tokio::time::timeout;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/platform_key_rotation.rs"]
mod tests;

const SHARED_LOCK: &str =
    "SELECT pg_try_advisory_lock_shared(hashtextextended('al1s-platform-key-rotation',0))";

pub(super) struct Fence {
    key_id: String,
    connection: Mutex<Option<PgConnection>>,
}

impl Fence {
    pub(super) fn new(key_id: String) -> Self {
        Self {
            key_id,
            connection: Mutex::new(None),
        }
    }

    pub(super) async fn ready(
        &self,
        pool: &PgPool,
        deadline: Duration,
        database_ready: bool,
    ) -> Result<bool, &'static str> {
        let mut connection = self.connection.lock().await;
        if let Some(connection) = connection.as_mut() {
            check(connection, deadline).await?;
        } else if database_ready {
            *connection = acquire(pool, deadline, &self.key_id).await?;
        }
        Ok(connection.is_some())
    }
}

pub(super) async fn acquire(
    pool: &PgPool,
    deadline: Duration,
    key_id: &str,
) -> Result<Option<PgConnection>, &'static str> {
    match timeout(deadline, connect(pool, key_id)).await {
        Ok(result) => result,
        Err(_) => Ok(None),
    }
}

async fn connect(pool: &PgPool, key_id: &str) -> Result<Option<PgConnection>, &'static str> {
    // A standalone connection keeps the fence out of the bounded worker pool.
    let options = pool.connect_options();
    let Ok(mut connection) = PgConnection::connect_with(&options).await else {
        return Ok(None);
    };
    let locked = sqlx::query_scalar::<_, bool>(SHARED_LOCK)
        .fetch_one(&mut connection)
        .await
        .map_err(|_| "cannot verify platform key rotation lock")?;
    if !locked {
        return Ok(None);
    }
    // A restarted writer with an old environment must never write into rotated rows.
    let wrong_key=sqlx::query_scalar::<_,bool>(
        "SELECT EXISTS(SELECT 1 FROM encrypted_secrets s WHERE ciphertext IS NOT NULL AND key_id IS DISTINCT FROM $1
                  AND (EXISTS(SELECT 1 FROM notification_channels WHERE secret_id=s.id)
                       OR EXISTS(SELECT 1 FROM bot_config_versions WHERE secret_id=s.id)))
              OR EXISTS(SELECT 1 FROM information_message_reviews WHERE body_cipher IS NOT NULL AND key_id IS DISTINCT FROM $1)
              OR EXISTS(SELECT 1 FROM interactive_sessions WHERE ciphertext IS NOT NULL AND key_id IS DISTINCT FROM $1)"
    ).bind(key_id).fetch_one(&mut connection).await.map_err(|_|"cannot verify platform encryption key alignment")?;
    if wrong_key {
        return Err("platform encryption key differs from stored ciphertext");
    }
    Ok(Some(connection))
}

pub(super) async fn check(
    connection: &mut PgConnection,
    deadline: Duration,
) -> Result<(), &'static str> {
    match timeout(deadline, connection.ping()).await {
        Ok(Ok(())) => Ok(()),
        _ => Err("platform key rotation fence connection was lost"),
    }
}
