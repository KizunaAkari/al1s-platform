use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{
    ApiError as Error,
    management::{
        CHANNEL_NOT_FOUND, DeliveryScope, REUSED_KEY, cancel_pending, event, require_version,
    },
    queries::CHANNEL,
};
use crate::{secret_cipher::SecretCipher, unicode::strip};

const NAME_INVALID: Error = Error::Invalid("invalid_channel_name", "Channel name is invalid");
const NAME_CONFLICT: Error = Error::Conflict(
    "notification_channel_conflict",
    "Channel name already exists",
);
const VERSION_CONFLICT: Error = Error::Conflict(
    "notification_channel_version_conflict",
    "Channel was modified by another request",
);
const BOT_SECRET: Error = Error::Invalid(
    "bot_secret_owned_elsewhere",
    "QQ and Discord secrets are managed by the Bot service boundary",
);

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Smtp,
    Qq,
    Discord,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Smtp => "smtp",
            Self::Qq => "qq",
            Self::Discord => "discord",
        }
    }

    fn from_db(value: &str) -> Result<Self, Error> {
        match value {
            "smtp" => Ok(Self::Smtp),
            "qq" => Ok(Self::Qq),
            "discord" => Ok(Self::Discord),
            _ => Err(Error::Incomplete),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct CreateChannel {
    kind: Kind,
    name: String,
    settings: Map<String, Value>,
    secret: Option<String>,
    bot_service_id: Option<Uuid>,
}

impl CreateChannel {
    pub(crate) fn valid_shape(&self) -> bool {
        (1..=100).contains(&self.name.chars().count())
            && self
                .secret
                .as_ref()
                .is_none_or(|value| value.chars().count() <= 4096)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SecretChange {
    #[default]
    Preserve,
    Set,
    Clear,
}

#[derive(Deserialize)]
pub(crate) struct UpdateChannel {
    name: Option<String>,
    settings: Option<Map<String, Value>>,
    enabled: Option<bool>,
    #[serde(default)]
    secret_change: SecretChange,
    secret: Option<String>,
    bot_service_id: Option<Uuid>,
}

impl UpdateChannel {
    pub(crate) fn valid_shape(&self) -> bool {
        self.name
            .as_ref()
            .is_none_or(|value| (1..=100).contains(&value.chars().count()))
            && self
                .secret
                .as_ref()
                .is_none_or(|value| value.chars().count() <= 4096)
    }
}

pub(crate) async fn create(
    pool: &PgPool,
    cipher: &SecretCipher,
    id: Uuid,
    body: CreateChannel,
    correlation: Uuid,
) -> Result<Value, Error> {
    let name = valid_name(&body.name)?;
    let settings = Value::Object(body.settings);
    validate_settings(body.kind, &settings)?;
    if body.kind != Kind::Smtp && body.secret.is_some() {
        return Err(BOT_SECRET);
    }
    let requested_secret = body.secret.as_deref().filter(|value| !value.is_empty());
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    validate_binding(&mut tx, body.kind, body.bot_service_id).await?;
    let secret = if let Some(secret) = requested_secret {
        Some(write_secret(&mut tx, cipher, id, secret, now).await?)
    } else {
        None
    };
    let sql=format!("INSERT INTO notification_channels AS c (id,kind,name,enabled,settings,secret_id,bot_service_id,
        row_version,created_at,updated_at) VALUES ($1,$2,$3,true,$4,$5,$6,1,$7,$7)
        ON CONFLICT DO NOTHING RETURNING {CHANNEL}");
    let inserted = sqlx::query_scalar::<_, Value>(&sql)
        .bind(id)
        .bind(body.kind.name())
        .bind(name)
        .bind(&settings)
        .bind(secret)
        .bind(body.bot_service_id)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(channel) = inserted {
        event(
            &mut tx,
            "notification.channel.created.v1",
            "notification_channel",
            id,
            correlation,
            now,
            json!({"channel_id":id,"kind":body.kind.name()}),
        )
        .await?;
        tx.commit().await?;
        return Ok(channel);
    }
    let sql=format!("SELECT {CHANNEL},c.deleted_at IS NOT NULL,s.ciphertext,s.key_id FROM notification_channels c
        LEFT JOIN encrypted_secrets s ON s.id=c.secret_id WHERE c.id=$1");
    let (existing, deleted, ciphertext, key) =
        sqlx::query_as::<_, (Value, bool, Option<String>, Option<String>)>(&sql)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(NAME_CONFLICT)?;
    if deleted
        || existing["kind"] != body.kind.name()
        || existing["name"] != name
        || existing["settings"] != settings
        || existing["bot_service_id"] != json!(body.bot_service_id)
    {
        return Err(REUSED_KEY);
    }
    let same_secret = match (requested_secret, ciphertext, key) {
        (None, None, _) => existing["secret_configured"] == false,
        (Some(requested), Some(ciphertext), Some(key)) => {
            cipher
                .decrypt(&ciphertext, &key)
                .map_err(|_| Error::Incomplete)?
                == requested
        }
        _ => false,
    };
    if !same_secret {
        return Err(REUSED_KEY);
    }
    // A replay returns the saved row and discards the provisional secret.
    tx.rollback().await?;
    Ok(existing)
}

struct Current {
    kind: Kind,
    name: String,
    settings: Value,
    enabled: bool,
    secret: Option<Uuid>,
    bot: Option<Uuid>,
    version: i32,
}

async fn current(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    expected: i128,
) -> Result<Current, Error> {
    let (kind,name,settings,enabled,secret,bot,version)=sqlx::query_as::<_,(String,String,Value,bool,Option<Uuid>,Option<Uuid>,i32)>(
        "SELECT kind,name,settings,enabled,secret_id,bot_service_id,row_version FROM notification_channels
         WHERE id=$1 AND deleted_at IS NULL FOR UPDATE").bind(id).fetch_optional(&mut **tx).await?.ok_or(CHANNEL_NOT_FOUND)?;
    require_version(version, expected)?;
    Ok(Current {
        kind: Kind::from_db(&kind)?,
        name,
        settings,
        enabled,
        secret,
        bot,
        version,
    })
}

pub(crate) async fn update(
    pool: &PgPool,
    cipher: &SecretCipher,
    id: Uuid,
    expected: i128,
    body: UpdateChannel,
    correlation: Uuid,
) -> Result<Value, Error> {
    if body.name.is_none()
        && body.settings.is_none()
        && body.enabled.is_none()
        && body.bot_service_id.is_none()
        && body.secret_change == SecretChange::Preserve
    {
        return Err(Error::Invalid(
            "no_notification_channel_changes",
            "No channel changes were supplied",
        ));
    }
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let existing = current(&mut tx, id, expected).await?;
    let name = valid_name(body.name.as_deref().unwrap_or(&existing.name))?;
    let settings = body
        .settings
        .map(Value::Object)
        .unwrap_or(existing.settings);
    validate_settings(existing.kind, &settings)?;
    let bot = body.bot_service_id.or(existing.bot);
    validate_binding(&mut tx, existing.kind, bot).await?;
    let secret = match body.secret_change {
        SecretChange::Set => {
            if existing.kind != Kind::Smtp {
                return Err(BOT_SECRET);
            }
            let secret = body
                .secret
                .as_deref()
                .filter(|value| !value.is_empty())
                .ok_or(Error::Invalid(
                    "notification_secret_required",
                    "A non-empty secret is required",
                ))?;
            Some(write_secret(&mut tx, cipher, id, secret, now).await?)
        }
        SecretChange::Clear => {
            if body.secret.is_some() {
                return Err(Error::Invalid(
                    "unexpected_notification_secret",
                    "Secret value must be omitted when clearing a secret",
                ));
            }
            None
        }
        SecretChange::Preserve => {
            if body.secret.is_some() {
                return Err(Error::Invalid(
                    "unexpected_notification_secret",
                    "Use secret_change=set to replace a secret",
                ));
            }
            existing.secret
        }
    };
    let enabled = body.enabled.unwrap_or(existing.enabled);
    let sql=format!("UPDATE notification_channels c SET name=$3,settings=$4,enabled=$5,secret_id=$6,bot_service_id=$7,
        row_version=c.row_version+1,updated_at=$8 WHERE c.id=$1 AND c.row_version=$2 RETURNING {CHANNEL}");
    let update = sqlx::query_scalar::<_, Value>(&sql)
        .bind(id)
        .bind(existing.version)
        .bind(name)
        .bind(settings)
        .bind(enabled)
        .bind(secret)
        .bind(bot)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await;
    let channel = match update {
        Err(sqlx::Error::Database(error))
            if error.constraint() == Some("uq_notification_channels_active_name") =>
        {
            return Err(NAME_CONFLICT);
        }
        result => result?.ok_or(VERSION_CONFLICT)?,
    };
    let cancelled = if existing.enabled && !enabled {
        cancel_pending(&mut tx, DeliveryScope::Channel, id, now).await?
    } else {
        0
    };
    if let Some(replaced) = existing.secret.filter(|old| Some(*old) != secret) {
        delete_unreferenced(&mut tx, replaced).await?;
    }
    event(&mut tx,"notification.channel.updated.v1","notification_channel",id,correlation,now,
        json!({"channel_id":id,"enabled":enabled,"cancelled_deliveries":cancelled,"row_version":channel["row_version"]})).await?;
    tx.commit().await?;
    Ok(channel)
}

pub(crate) async fn delete(
    pool: &PgPool,
    id: Uuid,
    expected: i128,
    correlation: Uuid,
) -> Result<(), Error> {
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let existing = current(&mut tx, id, expected).await?;
    let version=sqlx::query_scalar::<_,i32>("UPDATE notification_channels SET enabled=false,secret_id=NULL,
        deleted_at=$3,updated_at=$3,row_version=row_version+1 WHERE id=$1 AND row_version=$2 RETURNING row_version")
        .bind(id).bind(existing.version).bind(now).fetch_optional(&mut *tx).await?.ok_or(VERSION_CONFLICT)?;
    let routes=sqlx::query("UPDATE notification_routes SET enabled=false,deleted_at=$2,updated_at=$2,row_version=row_version+1
        WHERE channel_id=$1 AND deleted_at IS NULL").bind(id).bind(now).execute(&mut *tx).await?.rows_affected();
    let cancelled = cancel_pending(&mut tx, DeliveryScope::Channel, id, now).await?;
    if let Some(secret) = existing.secret {
        delete_unreferenced(&mut tx, secret).await?;
    }
    event(&mut tx,"notification.channel.deleted.v1","notification_channel",id,correlation,now,
        json!({"channel_id":id,"deleted_routes":routes,"cancelled_deliveries":cancelled,"row_version":version})).await?;
    tx.commit().await?;
    Ok(())
}

fn valid_name(name: &str) -> Result<&str, Error> {
    let name = strip(name);
    if name.is_empty() || name.chars().count() > 100 {
        return Err(NAME_INVALID);
    }
    Ok(name)
}

fn validate_settings(kind: Kind, settings: &Value) -> Result<(), Error> {
    if kind != Kind::Smtp {
        if crate::json_wire::default_python_size(settings) > 16_384 {
            return Err(Error::Invalid(
                "notification_channel_settings_too_large",
                "Channel settings exceed 16 KiB",
            ));
        }
        return Ok(());
    }
    if !settings["host"]
        .as_str()
        .is_some_and(|value| !strip(value).is_empty() && value.chars().count() <= 255)
    {
        return Err(Error::Invalid("invalid_smtp_host", "SMTP host is invalid"));
    }
    if !settings["port"]
        .as_u64()
        .is_some_and(|value| (1..=65535).contains(&value))
    {
        return Err(Error::Invalid("invalid_smtp_port", "SMTP port is invalid"));
    }
    if !settings["from_address"]
        .as_str()
        .is_some_and(|value| value.contains('@') && value.chars().count() <= 320)
    {
        return Err(Error::Invalid(
            "invalid_smtp_sender",
            "SMTP sender is invalid",
        ));
    }
    if !matches!(
        settings["security"].as_str(),
        Some("starttls" | "ssl" | "plain")
    ) {
        return Err(Error::Invalid(
            "invalid_smtp_security",
            "SMTP security mode is invalid",
        ));
    }
    if !settings["username"].is_null()
        && !settings["username"]
            .as_str()
            .is_some_and(|value| strip(value).chars().count() <= 320)
    {
        return Err(Error::Invalid(
            "invalid_smtp_username",
            "SMTP username is invalid",
        ));
    }
    if settings.get("timeout_seconds").is_some_and(|value| {
        !value
            .as_f64()
            .is_some_and(|value| (1.0..=60.0).contains(&value))
    }) {
        return Err(Error::Invalid(
            "invalid_smtp_timeout",
            "SMTP timeout is invalid",
        ));
    }
    Ok(())
}

async fn validate_binding(
    tx: &mut Transaction<'_, Postgres>,
    kind: Kind,
    bot: Option<Uuid>,
) -> Result<(), Error> {
    let expected = match kind {
        Kind::Smtp => {
            if bot.is_some() {
                return Err(Error::Invalid(
                    "smtp_channel_cannot_bind_bot",
                    "SMTP channel cannot bind a Bot service",
                ));
            }
            return Ok(());
        }
        Kind::Qq => "onebot_gateway",
        Kind::Discord => "discord_bridge",
    };
    let bot = bot.ok_or_else(|| {
        Error::InvalidDetail(
            "bot_service_binding_required",
            format!("{} channel requires a Bot service", kind.name()),
        )
    })?;
    let valid=sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM bot_services WHERE id=$1 AND kind=$2 AND enabled AND deleted_at IS NULL)")
        .bind(bot).bind(expected).fetch_one(&mut **tx).await?;
    if !valid {
        return Err(Error::InvalidDetail(
            "invalid_bot_service_binding",
            format!(
                "{} channel must reference an enabled {expected} service",
                kind.name()
            ),
        ));
    }
    Ok(())
}

async fn write_secret(
    tx: &mut Transaction<'_, Postgres>,
    cipher: &SecretCipher,
    channel: Uuid,
    secret: &str,
    now: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO encrypted_secrets (id,purpose,ciphertext,key_id,row_version,created_at,updated_at)
        VALUES ($1,$2,$3,$4,1,$5,$5)").bind(id).bind(format!("notification_channel:{channel}"))
        .bind(cipher.encrypt(secret)).bind(&cipher.key_id).bind(now).execute(&mut **tx).await?;
    Ok(id)
}

async fn delete_unreferenced(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(), sqlx::Error> {
    // Lock the key before the reference scan so a concurrent FK writer cannot race deletion.
    sqlx::query("SELECT id FROM encrypted_secrets WHERE id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "DELETE FROM encrypted_secrets WHERE id=$1
        AND NOT EXISTS(SELECT 1 FROM notification_channels WHERE secret_id=$1)
        AND NOT EXISTS(SELECT 1 FROM bot_config_versions WHERE secret_id=$1)
        AND NOT EXISTS(SELECT 1 FROM bot_ai_providers WHERE secret_id=$1)
        AND NOT EXISTS(SELECT 1 FROM bot_ai_chat_profiles WHERE secret_id=$1)
        AND NOT EXISTS(SELECT 1 FROM bot_drawing_settings WHERE resource_secret_id=$1)
        AND NOT EXISTS(SELECT 1 FROM bot_drawing_prompt_profile_revisions WHERE secret_id=$1)
        AND NOT EXISTS(SELECT 1 FROM bot_drawing_preset_revisions WHERE online_secret_id=$1)
        AND NOT EXISTS(SELECT 1 FROM bot_image_search_models WHERE secret_id=$1)
        AND NOT EXISTS(SELECT 1 FROM bot_image_search_browser_cookies WHERE secret_id=$1)",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
