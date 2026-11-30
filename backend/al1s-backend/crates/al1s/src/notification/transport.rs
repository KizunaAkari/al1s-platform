mod smtp;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/notification_wire.rs"]
mod notification_contract;

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, Url, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::evidence::{MAX_IMAGE, PNG};
use super::{Config, Failure, Message};
use crate::secret_cipher::SecretCipher;

pub(super) async fn send(
    pool: &PgPool,
    config: &Config,
    message: &Message<'_>,
) -> Result<String, Failure> {
    match message.delivery.kind.as_str() {
        "smtp" => smtp::send(message).await,
        "qq" => onebot(pool, config, message).await,
        "discord" => discord(pool, config, message).await,
        _ => Err(Failure::unavailable("KeyError")),
    }
}

struct Bot {
    settings: Value,
    token: Option<String>,
}

async fn bot(
    pool: &PgPool,
    cipher: &SecretCipher,
    service: Uuid,
    kind: &str,
) -> Result<Bot, Failure> {
    let row=sqlx::query(
        "SELECT s.kind,s.enabled,s.deleted_at IS NOT NULL AS deleted,s.applied_config_version_id,
            v.id AS version_id,v.settings,v.secret_id,x.ciphertext,x.key_id
         FROM bot_services s LEFT JOIN bot_config_versions v ON v.id=s.applied_config_version_id AND v.service_id=s.id
           LEFT JOIN encrypted_secrets x ON x.id=v.secret_id WHERE s.id=$1",
    ).bind(service).fetch_optional(pool).await.map_err(|_|Failure::unavailable("SQLAlchemyError"))?
        .ok_or_else(||Failure::adapter("bot_unavailable",false))?;
    let db = |_| Failure::unavailable("SQLAlchemyError");
    if !row.try_get::<bool, _>("enabled").map_err(db)?
        || row.try_get::<bool, _>("deleted").map_err(db)?
    {
        return Err(Failure::adapter("bot_unavailable", false));
    }
    if row.try_get::<String, _>("kind").map_err(db)? != kind {
        return Err(Failure::adapter("bot_kind_mismatch", false));
    }
    if row
        .try_get::<Option<Uuid>, _>("applied_config_version_id")
        .map_err(db)?
        .is_none()
    {
        return Err(Failure::adapter("bot_configuration_not_applied", true));
    }
    if row
        .try_get::<Option<Uuid>, _>("version_id")
        .map_err(db)?
        .is_none()
    {
        return Err(Failure::adapter("bot_configuration_invalid", false));
    }
    let token = if row
        .try_get::<Option<Uuid>, _>("secret_id")
        .map_err(db)?
        .is_some()
    {
        let ciphertext = row
            .try_get::<Option<String>, _>("ciphertext")
            .map_err(db)?
            .ok_or_else(|| Failure::adapter("bot_secret_unavailable", false))?;
        let key = row
            .try_get::<Option<String>, _>("key_id")
            .map_err(db)?
            .ok_or_else(|| Failure::adapter("bot_secret_unavailable", false))?;
        Some(
            cipher
                .decrypt(&ciphertext, &key)
                .map_err(|_| Failure::unavailable("SecretUnavailableError"))?,
        )
    } else {
        None
    };
    Ok(Bot {
        settings: row.try_get("settings").map_err(db)?,
        token,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum HttpFailure {
    Unknown,
    Http(bool),
    Oversize,
    Invalid,
}

impl HttpFailure {
    fn qq(self) -> Failure {
        match self {
            Self::Unknown => Failure::adapter("onebot_transport_unknown", true),
            Self::Http(retry) => Failure::adapter("onebot_http_error", retry),
            Self::Oversize => Failure::adapter("onebot_response_too_large", false),
            Self::Invalid => Failure::adapter("onebot_invalid_response", false),
        }
    }
    fn discord(self) -> Failure {
        match self {
            Self::Unknown => Failure::adapter("discord_transport_unknown", true),
            Self::Http(retry) => Failure::adapter("discord_http_error", retry),
            Self::Oversize => Failure::adapter("discord_response_too_large", false),
            Self::Invalid => Failure::adapter("discord_invalid_response", false),
        }
    }
}

async fn post(
    client: &Client,
    endpoint: Url,
    auth: Option<(&str, &str)>,
    body: &Value,
) -> Result<Value, HttpFailure> {
    let mut req = client
        .post(endpoint)
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(body).map_err(|_| HttpFailure::Invalid)?);
    if let Some((scheme, token)) = auth.filter(|(_, token)| !token.is_empty()) {
        let mut value = header::HeaderValue::from_str(&format!("{scheme} {token}"))
            .map_err(|_| HttpFailure::Unknown)?;
        value.set_sensitive(true);
        req = req.header(header::AUTHORIZATION, value);
    }
    let mut response = req.send().await.map_err(|_| HttpFailure::Unknown)?;
    if !response.status().is_success() {
        return Err(HttpFailure::Http(
            response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                || response.status().is_server_error(),
        ));
    }
    let mut content = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| HttpFailure::Unknown)? {
        if chunk.len() > 65536 - content.len() {
            return Err(HttpFailure::Oversize);
        }
        content.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&content).map_err(|_| HttpFailure::Invalid)
}

fn digits(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len())
        && !value.starts_with('0')
        && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn qq_target(value: &str) -> Option<(&'static str, &'static str, u64)> {
    let (scope, id) = value.split_once(':')?;
    if !digits(id, 1, 16) {
        return None;
    }
    let number = id.parse::<u64>().ok()?;
    if number > 9_007_199_254_740_991 {
        return None;
    }
    match scope {
        "private" => Some(("send_private_msg", "user_id", number)),
        "group" => Some(("send_group_msg", "group_id", number)),
        _ => None,
    }
}

fn endpoint(base: &str, action: &str) -> Result<Url, Failure> {
    let invalid = || Failure::adapter("onebot_invalid_endpoint", false);
    let parsed = Url::parse(base).map_err(|_| invalid())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(invalid());
    }
    Url::parse(&format!("{}/{action}", base.trim_end_matches('/'))).map_err(|_| invalid())
}

fn qq_body(
    key: &str,
    target: u64,
    body: &str,
    kind: &str,
    image: Option<&[u8]>,
) -> Result<Value, Failure> {
    let mut segments = vec![json!({"type":"text","data":{"text":body}})];
    if let Some(image) = image {
        if kind != "conditional_skip" || image.len() > MAX_IMAGE || !image.starts_with(PNG) {
            return Err(Failure::adapter("onebot_invalid_image", false));
        }
        segments.push(
            json!({"type":"image","data":{"file":format!("base64://{}",STANDARD.encode(image))}}),
        );
    }
    let mut payload = json!({"message":segments});
    payload[key] = json!(target);
    Ok(payload)
}

fn qq_receipt(result: &Value) -> Result<String, Failure> {
    if result["status"].as_str() != Some("ok") || result["retcode"].as_i64() != Some(0) {
        return Err(Failure::adapter("onebot_action_rejected", false));
    }
    let value = &result["data"]["message_id"];
    let id = match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(number) if number.is_i64() || number.is_u64() => Some(number.to_string()),
        _ => None,
    }
    .ok_or_else(|| Failure::adapter("onebot_receipt_invalid", false))?;
    let digits = id.strip_prefix('-').unwrap_or(&id);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Failure::adapter("onebot_receipt_invalid", false));
    }
    Ok(id)
}

async fn onebot(pool: &PgPool, config: &Config, message: &Message<'_>) -> Result<String, Failure> {
    let (Some(service), [target]) = (message.delivery.bot, message.delivery.targets.as_slice())
    else {
        return Err(Failure::adapter("onebot_invalid_delivery", false));
    };
    let (action, key, target) =
        qq_target(target).ok_or_else(|| Failure::adapter("onebot_invalid_target", false))?;
    let bot = bot(pool, &config.cipher, service, "onebot_gateway").await?;
    let base = bot.settings["ONEBOT_BASE_URL"]
        .as_str()
        .ok_or_else(|| Failure::adapter("onebot_invalid_endpoint", false))?;
    let payload = qq_body(
        key,
        target,
        &message.body,
        &message.delivery.notification_kind,
        message.image.as_deref(),
    )?;
    let result = post(
        &config.client,
        endpoint(base, action)?,
        bot.token.as_deref().map(|token| ("Bearer", token)),
        &payload,
    )
    .await
    .map_err(HttpFailure::qq)?;
    qq_receipt(&result)
}

fn discord_payload(body: &str, id: Uuid) -> Value {
    let hash = format!("{:x}", Sha256::digest(id.to_string().as_bytes()));
    json!({"content":body,"allowed_mentions":{"parse":[]},"nonce":&hash[..24],"enforce_nonce":true})
}

async fn discord(pool: &PgPool, config: &Config, message: &Message<'_>) -> Result<String, Failure> {
    let (Some(service), [target]) = (message.delivery.bot, message.delivery.targets.as_slice())
    else {
        return Err(Failure::adapter("discord_invalid_delivery", false));
    };
    let channel = target
        .strip_prefix("channel:")
        .filter(|id| digits(id, 17, 20))
        .ok_or_else(|| Failure::adapter("discord_invalid_message", false))?;
    if !(1..=2000).contains(&message.body.chars().count()) {
        return Err(Failure::adapter("discord_invalid_message", false));
    }
    let bot = bot(pool, &config.cipher, service, "discord_bridge").await?;
    let token = bot
        .token
        .as_deref()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Failure::adapter("discord_token_missing", false))?;
    let endpoint = Url::parse(&format!(
        "https://discord.com/api/v10/channels/{channel}/messages"
    ))
    .expect("validated Discord channel");
    let result = post(
        &config.client,
        endpoint,
        Some(("Bot", token)),
        &discord_payload(&message.body, message.delivery.id),
    )
    .await
    .map_err(HttpFailure::discord)?;
    result["id"]
        .as_str()
        .filter(|id| digits(id, 17, 20))
        .map(str::to_owned)
        .ok_or_else(|| Failure::adapter("discord_receipt_invalid", false))
}
