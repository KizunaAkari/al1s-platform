use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow, types::Json};
use url::Url;
use uuid::Uuid;

use crate::secret_cipher::SecretCipher;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/editor_store.rs"]
pub(crate) mod editor_store_tests;

pub(crate) const CHANNELS: [&str; 4] = ["video", "control", "screenshot", "foreground"];
pub(crate) const UPLINKS: [&str; 6] = [
    "video",
    "control",
    "screenshot",
    "foreground",
    "ocr",
    "app_icon",
];
pub(crate) const MAX_FRAME: usize = 16 * 1024 * 1024;
const FIELDS: &str = "id,terminal_id,device_id,status,create_deadline,row_version,error_code,ciphertext,key_id,terminal_instance_id";
const ACTIVE: &str = "('pending','active','closing')";

#[derive(Debug)]
pub(crate) enum Error {
    Missing(&'static str, &'static str),
    Conflict(&'static str, &'static str),
    Invalid(&'static str, &'static str),
    Secret,
    Database(sqlx::Error),
}

const NOT_FOUND: Error = Error::Missing("editor_session_not_found", "Editor Session not found");
const CHANGED: Error = Error::Conflict(
    "editor_concurrent_change",
    "Editor session changed concurrently",
);

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        if error
            .as_database_error()
            .and_then(|db| db.code())
            .is_some_and(|code| code.starts_with("23"))
        {
            CHANGED
        } else {
            Self::Database(error)
        }
    }
}

#[derive(Clone)]
pub(crate) struct Config {
    cipher: Arc<SecretCipher>,
    relay_origins: BTreeSet<String>,
    pub ca: Option<PathBuf>,
}

impl Config {
    pub(crate) fn new(key: &str, origins: &str, ca: &str) -> Result<Self, &'static str> {
        Ok(Self {
            cipher: Arc::new(SecretCipher::new(key)?),
            relay_origins: origins
                .split(',')
                .map(str::trim)
                .filter(|origin| !origin.is_empty())
                .map(|origin| origin.trim_end_matches('/').to_ascii_lowercase())
                .collect(),
            ca: (!ca.is_empty()).then(|| PathBuf::from(ca)),
        })
    }

    pub(crate) fn allows(&self, target: &str) -> bool {
        let Some(url) = validated_url(target) else {
            return false;
        };
        url.scheme() == "wss"
            && origin(target)
                .is_some_and(|value| self.relay_origins.contains(&value.to_ascii_lowercase()))
    }

    pub(crate) fn channel_target<'a>(
        &self,
        connection: &'a Connection,
        channel: &str,
    ) -> Option<&'a str> {
        let target = connection.get(&format!("{channel}_ws_url"))?;
        (reverse(connection) || self.allows(target)).then_some(target)
    }

    pub(crate) fn browser_connection(&self, id: Uuid, mut connection: Connection) -> Connection {
        connection.remove("app_icon_ws_url");
        connection.remove("ocr_ws_url");
        if !reverse(&connection)
            && connection
                .get("video_ws_url")
                .is_some_and(|target| self.allows(target))
        {
            for channel in CHANNELS {
                if let Some(value) = connection.get_mut(&format!("{channel}_ws_url")) {
                    *value = format!("/api/v1/editor-sessions/{id}/channels/{channel}");
                }
            }
            connection.remove("session_token");
        }
        connection
    }
}

pub(crate) type Connection = BTreeMap<String, String>;

pub(crate) fn reverse(connection: &Connection) -> bool {
    connection.get("transport").map(String::as_str) == Some("android-reverse-v1")
}

fn origin(raw: &str) -> Option<&str> {
    let (scheme, tail) = raw.split_once("://")?;
    let authority = tail.split('/').next()?;
    Some(&raw[..scheme.len() + 3 + authority.len()])
}

fn validated_url(raw: &str) -> Option<Url> {
    if raw.len() > 2048 || raw.chars().any(|c| c < ' ') || raw.contains([' ', '\\', '?', '#']) {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let authority = raw.split_once("://")?.1.split('/').next()?;
    (matches!(url.scheme(), "ws" | "wss")
        && url.host().is_some()
        && !authority.contains('@')
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

pub(crate) fn validate(connection: &Connection, id: Uuid) -> Result<(), Error> {
    let invalid = || Error::Invalid("invalid_editor_connection", "Unsupported editor connection");
    let url_error = || Error::Invalid("invalid_editor_url", "Invalid editor URL");
    if connection.get("scrcpy_version").map(String::as_str) != Some("3.3.4") {
        return Err(invalid());
    }
    let channels = connection
        .keys()
        .filter_map(|key| key.strip_suffix("_ws_url"))
        .collect::<BTreeSet<_>>();
    if !channels.iter().all(|channel| UPLINKS.contains(channel))
        || connection.keys().any(|key| {
            !matches!(
                key.as_str(),
                "transport" | "scrcpy_version" | "session_token"
            ) && !key.ends_with("_ws_url")
        })
    {
        return Err(invalid());
    }
    if reverse(connection) {
        if !CHANNELS.iter().all(|channel| channels.contains(channel))
            || connection.contains_key("session_token")
        {
            return Err(invalid());
        }
        for channel in channels {
            if connection[&format!("{channel}_ws_url")]
                != format!("/api/v1/editor-sessions/{id}/channels/{channel}")
            {
                return Err(url_error());
            }
        }
        return Ok(());
    }
    if connection.get("transport").map(String::as_str) != Some("scrcpy-managed-v1")
        || !channels.contains("video")
        || !channels.contains("control")
        || !connection.contains_key("session_token")
    {
        return Err(invalid());
    }
    let token = &connection["session_token"];
    if !(32..=128).contains(&token.len())
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        return Err(Error::Invalid(
            "invalid_editor_token",
            "Invalid editor token",
        ));
    }
    let mut origins = BTreeSet::new();
    for channel in channels {
        let raw = &connection[&format!("{channel}_ws_url")];
        let url = validated_url(raw).ok_or_else(url_error)?;
        let base = origin(raw).ok_or_else(url_error)?;
        let suffix = format!("/scrcpy/{token}/{}", channel.replace('_', "-"));
        if url.path() != suffix || &raw[base.len()..] != suffix {
            return Err(url_error());
        }
        origins.insert(base);
    }
    if origins.len() != 1 {
        return Err(invalid());
    }
    Ok(())
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Pending,
    Active,
    Closing,
    Closed,
    Failed,
    Expired,
}

impl Status {
    fn decode(value: &str) -> Result<Self, Error> {
        match value {
            "pending" => Ok(Self::Pending),
            "active" => Ok(Self::Active),
            "closing" => Ok(Self::Closing),
            "closed" => Ok(Self::Closed),
            "failed" => Ok(Self::Failed),
            "expired" => Ok(Self::Expired),
            _ => Err(Error::Secret),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Closing => "closing",
            Self::Closed => "closed",
            Self::Failed => "failed",
            Self::Expired => "expired",
        }
    }
    fn active(self) -> bool {
        matches!(self, Self::Pending | Self::Active | Self::Closing)
    }
}

#[derive(Serialize)]
pub(crate) struct Session {
    pub session_id: Uuid,
    pub terminal_id: Uuid,
    pub device_id: Uuid,
    pub status: Status,
    create_deadline: DateTime<Utc>,
    row_version: i32,
    error_code: Option<String>,
    #[serde(skip)]
    ciphertext: Option<String>,
    #[serde(skip)]
    key_id: Option<String>,
    #[serde(skip)]
    pub instance: Option<Uuid>,
}

impl Session {
    fn from_row(row: PgRow) -> Result<Self, Error> {
        Ok(Self {
            session_id: row.try_get("id")?,
            terminal_id: row.try_get("terminal_id")?,
            device_id: row.try_get("device_id")?,
            status: Status::decode(row.try_get::<&str, _>("status")?)?,
            create_deadline: row.try_get("create_deadline")?,
            row_version: row.try_get("row_version")?,
            error_code: row.try_get("error_code")?,
            ciphertext: row.try_get("ciphertext")?,
            key_id: row.try_get("key_id")?,
            instance: row.try_get("terminal_instance_id")?,
        })
    }
    fn open(&self, cipher: &SecretCipher) -> Result<Option<Connection>, Error> {
        if self.status != Status::Active {
            return Ok(None);
        }
        let (Some(body), Some(key)) = (&self.ciphertext, &self.key_id) else {
            return Err(Error::Secret);
        };
        let json = cipher.decrypt(body, key).map_err(|_| Error::Secret)?;
        let body: Value = serde_json::from_str(&json).map_err(|_| Error::Secret)?;
        if body["identity"] != json!([self.session_id, self.terminal_id, self.device_id]) {
            return Err(Error::Secret);
        }
        let connection = serde_json::from_value::<Connection>(body["connection"].clone())
            .map_err(|_| Error::Secret)?;
        validate(&connection, self.session_id)?;
        Ok(Some(connection))
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    pool: PgPool,
    cipher: Arc<SecretCipher>,
}

impl Store {
    pub fn new(pool: PgPool, config: &Config) -> Self {
        Self {
            pool,
            cipher: config.cipher.clone(),
        }
    }

    pub async fn create(&self, device: Uuid, request: Uuid) -> Result<Session, Error> {
        let mut tx = self.pool.begin().await?;
        let terminal = target(&mut tx, device, true).await?;
        let query = format!("SELECT {FIELDS} FROM interactive_sessions WHERE request_id=$1");
        if let Some(row) = sqlx::query(&query)
            .bind(request)
            .fetch_optional(&mut *tx)
            .await?
        {
            let existing = Session::from_row(row)?;
            if existing.device_id != device {
                return Err(Error::Conflict(
                    "editor_idempotency_conflict",
                    "Request belongs to another device",
                ));
            }
            tx.commit().await?;
            return Ok(existing);
        }
        let now = Utc::now();
        if let Some(existing) = for_device(&mut tx, device, true).await? {
            let changed = expire(&mut tx, existing, now).await?;
            if changed.status.active() {
                return Err(Error::Conflict(
                    "editor_device_busy",
                    "Device already has an editor session",
                ));
            }
        }
        let insert=format!(
            "INSERT INTO interactive_sessions (id,terminal_id,device_id,request_id,status,created_at,create_deadline,updated_at,row_version)
             VALUES ($1,$2,$3,$4,'pending',$5,$6,$5,1) RETURNING {FIELDS}");
        let row = sqlx::query(&insert)
            .bind(Uuid::new_v4())
            .bind(terminal)
            .bind(device)
            .bind(request)
            .bind(now)
            .bind(now + TimeDelta::seconds(30))
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Session::from_row(row)
    }

    pub async fn current(&self, device: Uuid) -> Result<Option<Session>, Error> {
        let mut tx = self.pool.begin().await?;
        let terminal = target(&mut tx, device, false).await?;
        let current = match for_device(&mut tx, device, false).await? {
            Some(item) if item.terminal_id == terminal => {
                Some(expire(&mut tx, item, Utc::now()).await?)
            }
            _ => None,
        };
        tx.commit().await?;
        Ok(current.filter(|item| item.status.active()))
    }

    pub async fn detail(&self, id: Uuid) -> Result<(Session, Option<Connection>), Error> {
        let mut tx = self.pool.begin().await?;
        let session = get(&mut tx, id, false).await?;
        if target(&mut tx, session.device_id, false).await? != session.terminal_id {
            return Err(NOT_FOUND);
        }
        let session = expire(&mut tx, session, Utc::now()).await?;
        let connection = session.open(&self.cipher)?;
        tx.commit().await?;
        Ok((session, connection))
    }

    pub async fn close(&self, id: Uuid) -> Result<Session, Error> {
        let mut tx = self.pool.begin().await?;
        let now = Utc::now();
        let current = get(&mut tx, id, true).await?;
        let current = expire(&mut tx, current, now).await?;
        let statement = match current.status {
            Status::Active => Some("closing"),
            Status::Pending => Some("closed"),
            _ => None,
        };
        if let Some(next) = statement {
            let query = format!(
                "UPDATE interactive_sessions SET status=$3,updated_at=$4,row_version=row_version+1
                WHERE id=$1 AND row_version=$2 RETURNING {FIELDS}"
            );
            let row = sqlx::query(&query)
                .bind(id)
                .bind(current.row_version)
                .bind(next)
                .bind(now)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(CHANGED)?;
            tx.commit().await?;
            return Session::from_row(row);
        }
        tx.commit().await?;
        Ok(current)
    }

    pub async fn list_terminal(&self, terminal: Uuid, limit: u8) -> Result<Vec<Session>, Error> {
        let query = format!(
            "SELECT {FIELDS} FROM interactive_sessions WHERE terminal_id=$1
            AND status IN {ACTIVE} ORDER BY created_at,id LIMIT $2"
        );
        sqlx::query(&query)
            .bind(terminal)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(Session::from_row)
            .collect()
    }

    pub async fn report(
        &self,
        id: Uuid,
        terminal: Uuid,
        instance: Uuid,
        status: Status,
        connection: Option<Connection>,
    ) -> Result<Session, Error> {
        if !matches!(status, Status::Active | Status::Closed | Status::Failed) {
            return Err(Error::Invalid(
                "invalid_editor_report",
                "Invalid editor report state",
            ));
        }
        let mut tx = self.pool.begin().await?;
        let observed = get(&mut tx, id, false).await?;
        report_authority(&mut tx, &observed, terminal, status).await?;
        if !self.report_changes(&observed, instance, status, connection.as_ref(), Utc::now())? {
            tx.commit().await?;
            return Ok(observed);
        }
        let current = get(&mut tx, id, true).await?;
        report_authority(&mut tx, &current, terminal, status).await?;
        let now = Utc::now();
        let current = expire(&mut tx, current, now).await?;
        if !self.report_changes(&current, instance, status, connection.as_ref(), now)? {
            tx.commit().await?;
            return Ok(current);
        }
        let (body, key, next_instance, code) = if status == Status::Active {
            let Some(connection) = connection else {
                return Err(Error::Invalid(
                    "editor_connection_required",
                    "Connection is required",
                ));
            };
            let data = json!({"identity":[id,terminal,current.device_id],"connection":connection});
            (
                Some(self.cipher.encrypt(&data.to_string())),
                Some(self.cipher.key_id.as_str()),
                Some(instance),
                None,
            )
        } else {
            (
                None,
                None,
                current.instance,
                (status == Status::Failed).then_some("terminal_editor_failed"),
            )
        };
        let query = format!(
            "UPDATE interactive_sessions SET status=$3,ciphertext=$4,key_id=$5,
            terminal_instance_id=$6,error_code=$7,updated_at=$8,row_version=row_version+1
            WHERE id=$1 AND row_version=$2 RETURNING {FIELDS}"
        );
        let row = sqlx::query(&query)
            .bind(id)
            .bind(current.row_version)
            .bind(status.name())
            .bind(body)
            .bind(key)
            .bind(next_instance)
            .bind(code)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(CHANGED)?;
        tx.commit().await?;
        Session::from_row(row)
    }

    fn report_changes(
        &self,
        current: &Session,
        instance: Uuid,
        status: Status,
        connection: Option<&Connection>,
        now: DateTime<Utc>,
    ) -> Result<bool, Error> {
        if current.status == Status::Pending && current.create_deadline <= now {
            return Ok(true);
        }
        if !current.status.active()
            || (current.status == Status::Closing && status != Status::Closed)
        {
            return Ok(false);
        }
        if status == Status::Active {
            let connection = connection.ok_or(Error::Invalid(
                "editor_connection_required",
                "Connection is required",
            ))?;
            validate(connection, current.session_id)?;
            if current.status == Status::Active {
                if current.instance != Some(instance)
                    || current.open(&self.cipher)?.as_ref() != Some(connection)
                {
                    return Err(Error::Conflict(
                        "editor_report_conflict",
                        "Editor connection already activated",
                    ));
                }
                return Ok(false);
            }
        }
        Ok(true)
    }
}

async fn report_authority(
    tx: &mut Transaction<'_, Postgres>,
    session: &Session,
    terminal: Uuid,
    status: Status,
) -> Result<(), Error> {
    if session.terminal_id != terminal
        || (status == Status::Active && target(tx, session.device_id, false).await? != terminal)
    {
        return Err(NOT_FOUND);
    }
    Ok(())
}

async fn target(
    tx: &mut Transaction<'_, Postgres>,
    device: Uuid,
    lock: bool,
) -> Result<Uuid, Error> {
    let lock_sql = if lock { " FOR UPDATE OF d" } else { "" };
    let query=format!("SELECT d.managing_terminal_id,p.provider_keys FROM target_devices d
          JOIN terminals t ON t.id=d.managing_terminal_id
          LEFT JOIN terminal_capability_profiles p ON p.id=t.current_capability_profile_id
        WHERE d.id=$1 AND d.deleted_at IS NULL AND t.deleted_at IS NULL
          AND ((d.mode='mounted' AND t.terminal_type='linux') OR (d.mode='standalone' AND t.terminal_type='android')){lock_sql}");
    let target = sqlx::query_as::<_, (Uuid, Option<Json<Vec<String>>>)>(&query)
        .bind(device)
        .fetch_optional(&mut **tx)
        .await?;
    // Device path writers take the same target lock before changing authority.
    if lock && sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM device_authorities WHERE device_id=$1 AND state<>'active')",
    )
    .bind(device)
    .fetch_one(&mut **tx)
    .await?
    {
        return Err(Error::Conflict(
            "device_handoff_in_progress",
            "Device input authority is changing",
        ));
    }
    let (terminal, providers) = target.ok_or(Error::Missing(
        "mounted_linux_device_not_found",
        "Mounted Linux Device not found",
    ))?;
    if lock && !providers.is_some_and(|keys| keys.0.iter().any(|key| key == "editor-session-v1")) {
        return Err(Error::Conflict(
            "editor_capability_unavailable",
            "Terminal editor capability unavailable",
        ));
    }
    Ok(terminal)
}

async fn get(tx: &mut Transaction<'_, Postgres>, id: Uuid, lock: bool) -> Result<Session, Error> {
    let lock_sql = if lock { " FOR UPDATE" } else { "" };
    let query = format!("SELECT {FIELDS} FROM interactive_sessions WHERE id=$1{lock_sql}");
    Session::from_row(
        sqlx::query(&query)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(NOT_FOUND)?,
    )
}

async fn for_device(
    tx: &mut Transaction<'_, Postgres>,
    device: Uuid,
    lock: bool,
) -> Result<Option<Session>, Error> {
    let lock_sql = if lock { " FOR UPDATE" } else { "" };
    let query = format!(
        "SELECT {FIELDS} FROM interactive_sessions WHERE device_id=$1 AND status IN {ACTIVE}{lock_sql}"
    );
    sqlx::query(&query)
        .bind(device)
        .fetch_optional(&mut **tx)
        .await?
        .map(Session::from_row)
        .transpose()
}

async fn expire(
    tx: &mut Transaction<'_, Postgres>,
    session: Session,
    now: DateTime<Utc>,
) -> Result<Session, Error> {
    if session.status != Status::Pending || session.create_deadline > now {
        return Ok(session);
    }
    let query = format!(
        "UPDATE interactive_sessions SET status='expired',updated_at=$2,row_version=row_version+1
        WHERE id=$1 AND status='pending' AND create_deadline<=$2 RETURNING {FIELDS}"
    );
    let id = session.session_id;
    match sqlx::query(&query)
        .bind(id)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?
    {
        Some(row) => Session::from_row(row),
        None => get(tx, id, false).await,
    }
}
