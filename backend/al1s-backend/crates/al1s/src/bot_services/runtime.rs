use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::{Client, Response, Url, header};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::{Error, MISSING};
use crate::secret_cipher::SecretCipher;

const CHANGED: Error = Error::Conflict("gateway_candidate_changed", "Candidate changed");
const MAX_RESPONSE_BYTES: usize = 65536;
const DISCORD_APPLICATION_URL: &str = "https://discord.com/api/v10/oauth2/applications/@me";

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/bot_runtime_http.rs"]
mod tests;

#[derive(Clone)]
pub(crate) struct Network {
    client: Client,
    discord: Url,
    pub native_ui: Option<String>,
}

impl Network {
    pub(crate) fn new(native_ui: &str) -> Result<Self, &'static str> {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .user_agent("AL1S/0.1")
            .build()
            .map_err(|_| "cannot build Bot probe client")?;
        Ok(Self {
            client,
            discord: Url::parse(DISCORD_APPLICATION_URL).expect("fixed Discord endpoint"),
            native_ui: safe_ui(native_ui).map(str::to_owned),
        })
    }

    async fn onebot(&self, url: Url, token: Option<&str>, seconds: u64) -> Result<Value, ()> {
        let mut request = self
            .client
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .body("{}")
            .timeout(Duration::from_secs(seconds));
        if let Some(token) = token.filter(|value| !value.is_empty()) {
            request = request.header(header::AUTHORIZATION, authorization("Bearer", token)?);
        }
        let response = request.send().await.map_err(|_| ())?;
        if !response.status().is_success() {
            return Err(());
        }
        read_json(response).await.map_err(|_| ())
    }

    pub(crate) async fn discord_application_id(&self, token: &str) -> Result<Value, Error> {
        let token = crate::unicode::strip(token);
        if !(30..=512).contains(&token.len())
            || !token.bytes().all(|byte| (33..=126).contains(&byte))
        {
            return Err(Error::Invalid(
                "invalid_discord_token",
                "请填写有效的 Discord Bot Token。",
            ));
        }
        const UNAVAILABLE: Error = Error::External(
            503,
            "discord_lookup_unavailable",
            "暂时无法连接 Discord; 请稍后重试。",
        );
        const INVALID: Error =
            Error::External(502, "discord_lookup_failed", "Discord 返回的应用信息无效。");
        let auth = authorization("Bot", token).map_err(|_| UNAVAILABLE)?;
        let response = self
            .client
            .get(self.discord.clone())
            .header(header::AUTHORIZATION, auth)
            .header(header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .map_err(|_| UNAVAILABLE)?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                401 | 403 => Error::External(
                    422,
                    "discord_token_rejected",
                    "Discord 未接受这个 Bot Token; 请检查后重试。",
                ),
                429 => Error::External(
                    429,
                    "discord_rate_limited",
                    "Discord 暂时限制查询; 请稍后重试。",
                ),
                _ => Error::External(
                    502,
                    "discord_lookup_failed",
                    "暂时无法从 Discord 获取应用 ID; 请稍后重试。",
                ),
            });
        }
        let body = read_json(response).await.map_err(|error| match error {
            ReadError::Transport => UNAVAILABLE,
            ReadError::Invalid => INVALID,
        })?;
        let id = body["id"]
            .as_str()
            .filter(|id| (17..=20).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_digit()))
            .ok_or(Error::External(
                502,
                "discord_lookup_failed",
                "Discord 返回的应用 ID 无效。",
            ))?;
        Ok(json!({"application_id":id}))
    }
}

fn authorization(scheme: &str, token: &str) -> Result<header::HeaderValue, ()> {
    let mut value = header::HeaderValue::from_str(&format!("{scheme} {token}")).map_err(|_| ())?;
    value.set_sensitive(true);
    Ok(value)
}

enum ReadError {
    Transport,
    Invalid,
}

async fn read_json(mut response: Response) -> Result<Value, ReadError> {
    if response
        .content_length()
        .is_some_and(|size| size > MAX_RESPONSE_BYTES as u64)
    {
        return Err(ReadError::Invalid);
    }
    let mut bytes = Vec::new();
    while let Some(part) = response.chunk().await.map_err(|_| ReadError::Transport)? {
        if part.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return Err(ReadError::Invalid);
        }
        bytes.extend_from_slice(&part);
    }
    serde_json::from_slice(&bytes).map_err(|_| ReadError::Invalid)
}

fn safe_ui(value: &str) -> Option<&str> {
    if value.chars().any(char::is_whitespace) || value.contains('\\') {
        return None;
    }
    let url = Url::parse(value).ok()?;
    let (_, address) = value.split_once("://")?;
    let (authority, raw_path) = address.split_once('/').unwrap_or((address, ""));
    let host = authority.split(':').next()?;
    (url.scheme() == "https"
        && (host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost"))
        && raw_path.is_empty()
        && url.path() == "/"
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(value)
}

fn endpoint(settings: &Value, action: &str) -> Option<Url> {
    let base = settings["ONEBOT_BASE_URL"].as_str()?;
    if base.chars().any(char::is_whitespace) || base.contains('\\') {
        return None;
    }
    let url = Url::parse(base).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Url::parse(&format!("{}/{action}", base.trim_end_matches('/'))).ok()
}

fn secret(
    cipher: &SecretCipher,
    token: Option<&str>,
    key: Option<&str>,
) -> Result<Option<String>, Error> {
    match (token, key) {
        (Some(token), Some(key)) => cipher
            .decrypt(token, key)
            .map(Some)
            .map_err(|_| Error::Incomplete),
        (None, None) => Ok(None),
        _ => Err(Error::Incomplete),
    }
}

fn status(
    id: Uuid,
    now: DateTime<Utc>,
    state: &str,
    reason: &str,
    observed: Option<DateTime<Utc>>,
    error: Option<&str>,
) -> Value {
    json!({"service_id":id,"state":state,"checked_at":now,"observed_at":observed,"reason_code":reason,"error_code":error})
}

pub(crate) async fn status_for(
    pool: &PgPool,
    cipher: &SecretCipher,
    network: &Network,
    service: Uuid,
) -> Result<Value, Error> {
    let row=sqlx::query("SELECT b.enabled,b.kind,b.applied_config_version_id,v.settings,s.ciphertext,s.key_id,
        h.config_version_id AS reported_version,h.diagnostics,h.reported_at
        FROM bot_services b LEFT JOIN bot_config_versions v ON v.id=b.applied_config_version_id AND v.service_id=b.id
            AND b.kind='onebot_gateway' AND b.enabled
        LEFT JOIN encrypted_secrets s ON s.id=v.secret_id LEFT JOIN LATERAL (
            SELECT h.config_version_id,h.diagnostics,h.reported_at FROM bot_health_reports h
            WHERE h.service_id=b.id AND b.enabled AND b.kind='discord_bridge' AND b.applied_config_version_id IS NOT NULL
            ORDER BY h.reported_at DESC,h.id DESC LIMIT 1
        ) h ON true WHERE b.id=$1 AND b.deleted_at IS NULL")
        .bind(service).fetch_optional(pool).await?.ok_or(MISSING)?;
    let now = Utc::now();
    if !row.try_get::<bool, _>("enabled")? {
        return Ok(status(service, now, "disabled", "disabled", None, None));
    }
    let Some(version) = row.try_get::<Option<Uuid>, _>("applied_config_version_id")? else {
        return Ok(status(
            service,
            now,
            "unconfigured",
            "unconfigured",
            None,
            None,
        ));
    };
    if row.try_get::<&str, _>("kind")? == "onebot_gateway" {
        let outcome = async {
            let settings = row
                .try_get::<Option<Value>, _>("settings")
                .map_err(|_| ())?
                .ok_or(())?;
            let endpoint = endpoint(&settings, "get_status").ok_or(())?;
            let token = row
                .try_get::<Option<&str>, _>("ciphertext")
                .map_err(|_| ())?;
            let key = row.try_get::<Option<&str>, _>("key_id").map_err(|_| ())?;
            let token = secret(cipher, token, key).map_err(|_| ())?;
            network.onebot(endpoint, token.as_deref(), 3).await
        }
        .await;
        let Ok(value) = outcome else {
            return Ok(status(
                service,
                now,
                "unknown",
                "qq_status_unavailable",
                None,
                None,
            ));
        };
        let (Some(online), Some(good)) = (
            value["data"]["online"].as_bool(),
            value["data"]["good"].as_bool(),
        ) else {
            return Ok(status(
                service,
                now,
                "unknown",
                "qq_status_invalid",
                None,
                None,
            ));
        };
        if !onebot_ok(&value) {
            return Ok(status(
                service,
                now,
                "unknown",
                "qq_status_invalid",
                None,
                None,
            ));
        }
        let (state, reason) = if !online {
            ("offline", "qq_not_logged_in")
        } else if !good {
            ("offline", "qq_gateway_unhealthy")
        } else {
            ("online", "online")
        };
        return Ok(status(service, now, state, reason, Some(now), None));
    }
    let Some(observed) = row.try_get::<Option<DateTime<Utc>>, _>("reported_at")? else {
        return Ok(status(
            service,
            now,
            "unknown",
            "discord_heartbeat_missing",
            None,
            None,
        ));
    };
    let reported = row.try_get::<Option<Uuid>, _>("reported_version")?;
    let diagnostics = row.try_get::<Value, _>("diagnostics")?;
    let error = diagnostics["runtime_error_code"].as_str().filter(|value| {
        matches!(
            *value,
            "discord_login_timeout"
                | "discord_authentication_failed"
                | "discord_connection_error"
                | "discord_gateway_disconnected"
                | "discord_client_error"
        )
    });
    let reason = if now - observed > TimeDelta::seconds(90) {
        "discord_heartbeat_stale"
    } else if reported != Some(version) {
        "discord_config_mismatch"
    } else if diagnostics["shutting_down"] == true {
        "discord_stopping"
    } else if diagnostics["discord_ready"] != true {
        "discord_disconnected"
    } else {
        "online"
    };
    Ok(status(
        service,
        now,
        if reason == "online" {
            "online"
        } else {
            "offline"
        },
        reason,
        Some(observed),
        error,
    ))
}

fn onebot_ok(value: &Value) -> bool {
    value["status"] == "ok" && value["retcode"].as_i64() == Some(0)
}

pub(crate) async fn probe(
    pool: &PgPool,
    cipher: &SecretCipher,
    network: &Network,
    service: Uuid,
) -> Result<Value, Error> {
    let row=sqlx::query("SELECT a.id AS application_id,a.config_version_id,v.settings,s.ciphertext,s.key_id
        FROM bot_services b LEFT JOIN bot_config_applications a ON a.config_version_id=b.desired_config_version_id
            AND a.service_id=b.id AND a.status='pending'
        LEFT JOIN bot_config_versions v ON v.id=a.config_version_id AND v.service_id=b.id
        LEFT JOIN encrypted_secrets s ON s.id=v.secret_id
        WHERE b.id=$1 AND b.enabled AND b.kind='onebot_gateway' AND b.deleted_at IS NULL")
        .bind(service).fetch_optional(pool).await?.ok_or(Error::Missing("gateway_not_found","Enabled gateway required"))?;
    let application = row
        .try_get::<Option<Uuid>, _>("application_id")?
        .ok_or(Error::Conflict(
            "gateway_no_candidate",
            "No pending configuration",
        ))?;
    let version = row.try_get::<Uuid, _>("config_version_id")?;
    let settings = row
        .try_get::<Option<Value>, _>("settings")?
        .ok_or(Error::Conflict(
            "gateway_config_missing",
            "Configuration missing",
        ))?;
    let token = secret(cipher, row.try_get("ciphertext")?, row.try_get("key_id")?)?;
    let target = endpoint(&settings, "get_login_info")
        .ok_or(Error::Invalid("gateway_invalid_url", "Invalid gateway URL"))?;
    let valid = network
        .onebot(target, token.as_deref(), 20)
        .await
        .is_ok_and(|value| {
            onebot_ok(&value) && value["data"]["user_id"].as_u64().is_some_and(|id| id > 0)
        });
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM bot_services WHERE id=$1 AND enabled
        AND desired_config_version_id=$2 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(service)
    .bind(version)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(CHANGED)?;
    let state = if valid { "applied" } else { "rejected" };
    let settled=sqlx::query("UPDATE bot_config_applications SET status=$4,worker_instance_id='platform-gateway-probe',
          error_code=$5,error_summary=$6,receipt_event_id=gen_random_uuid(),completed_at=$7,row_version=row_version+1
        WHERE id=$1 AND service_id=$2 AND config_version_id=$3 AND status='pending'")
        .bind(application).bind(service).bind(version).bind(state).bind((!valid).then_some("gateway_probe_failed"))
        .bind((!valid).then_some("Gateway connection or login unavailable")).bind(now).execute(&mut *tx).await?.rows_affected();
    if settled != 1 {
        return Err(CHANGED);
    }
    if valid {
        sqlx::query("UPDATE bot_services SET applied_config_version_id=$2,row_version=row_version+1,updated_at=$3 WHERE id=$1")
            .bind(service).bind(version).bind(now).execute(&mut *tx).await?;
    }
    sqlx::query("INSERT INTO audit_logs(id,actor_type,action,target_type,target_id,correlation_id,details,owner_module)
        VALUES(gen_random_uuid(),'administrator','bot.gateway.probed','bot_service',$1,$2,$3,'information')")
        .bind(service).bind(application).bind(json!({"applied":valid,"config_version_id":version})).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(json!({"applied":valid,"status":state}))
}
