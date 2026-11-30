use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::bot_control::Alias;

const KEYS: [&str; 4] = ["platform", "postgresql", "s3", "mqtt"];
const HOST_BODY_BOUND: usize = 128 * 1024;

// The cursor is the last terminal included in the page, independently of its Maa row.
const PROFILES: &str = "SELECT t.id, t.display_name, t.service_status, t.agent_version, \
    p.architecture, p.created_at AS observed_at, coalesce(p.details, '{}'::jsonb) AS details, \
    t.last_seen_at FROM terminals t LEFT JOIN terminal_capability_profiles p \
    ON t.current_capability_profile_id = p.id \
    WHERE t.terminal_type = 'linux' AND t.deleted_at IS NULL";

#[derive(Clone)]
pub struct ComponentInventory {
    pool: PgPool,
    host: Option<InventoryHost>,
}

#[derive(Clone)]
pub struct InventoryHost {
    http: reqwest::Client,
    endpoint: reqwest::Url,
    token: String,
}

impl InventoryHost {
    #[cfg(test)]
    pub(crate) fn loopback_fixture(address: std::net::SocketAddr, token: &str) -> Self {
        assert!(address.ip().is_loopback());
        let mut host = Self::new("https://localhost", token.to_owned(), None).unwrap();
        host.endpoint = reqwest::Url::parse(&format!("http://{address}/")).unwrap();
        host
    }

    pub fn new(url: &str, token: String, ca: Option<&[u8]>) -> Result<Self, &'static str> {
        if url.contains('\\') || url.chars().any(char::is_whitespace) {
            return Err("invalid component host URL");
        }
        let url = reqwest::Url::parse(url).map_err(|_| "invalid component host URL")?;
        if url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
            || token.chars().count() < 32
        {
            return Err("invalid component host configuration");
        }
        let mut http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .timeout(Duration::from_secs(15));
        if let Some(ca) = ca {
            for certificate in
                reqwest::Certificate::from_pem_bundle(ca).map_err(|_| "invalid component CA")?
            {
                http = http.add_root_certificate(certificate);
            }
        }
        let http = http
            .build()
            .map_err(|_| "component host client unavailable")?;
        Ok(Self {
            http,
            endpoint: url,
            token,
        })
    }

    pub(crate) fn authenticates(&self, credential: &str) -> bool {
        credential
            .strip_prefix("Bearer ")
            .is_some_and(|token| bool::from(token.as_bytes().ct_eq(self.token.as_bytes())))
    }

    pub(crate) fn credential(&self) -> &[u8] {
        self.token.as_bytes()
    }

    pub(crate) async fn request<T: DeserializeOwned>(
        &self,
        route: &str,
        body: Option<Value>,
    ) -> Option<T> {
        let timeout = if route == "inventory" { 25 } else { 15 };
        self.request_bounded(route, body, Duration::from_secs(timeout), HOST_BODY_BOUND)
            .await
            .ok()
    }

    pub(crate) async fn request_bounded<T: DeserializeOwned>(
        &self,
        route: &str,
        body: Option<Value>,
        timeout: Duration,
        limit: usize,
    ) -> Result<T, Option<u16>> {
        let endpoint = self.endpoint.join(route).map_err(|_| None)?;
        if endpoint.origin() != self.endpoint.origin() {
            return Err(None);
        }
        let request = match body {
            Some(body) => self
                .http
                .post(endpoint)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string()),
            None => self.http.get(endpoint),
        };
        let mut response = request
            .timeout(timeout)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|_| None)?;
        if !response.status().is_success() {
            return Err(Some(response.status().as_u16()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| None)? {
            if chunk.len() > limit - bytes.len() {
                return Err(None);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| None)
    }

    async fn observed(&self, include_bots: bool) -> Option<Vec<NativeObservation>> {
        #[derive(Deserialize)]
        struct Wire {
            items: Vec<Value>,
        }
        let route = if include_bots {
            "inventory"
        } else {
            "inventory?include_bots=false"
        };
        let Wire { items } = self.request(route, None).await?;
        if items.len() > 8 {
            return None;
        }
        Some(
            items
                .into_iter()
                .filter_map(|value| serde_json::from_value(value).ok())
                .collect(),
        )
    }

    pub(crate) async fn bot_entry(&self, alias: Alias) -> Option<Entry> {
        let component = match alias {
            Alias::Qq => "qq-bot",
            Alias::Discord => "discord-bot",
        };
        let observed = self
            .observed(true)
            .await?
            .into_iter()
            .find(|entry| entry.component == component && entry.valid())?;
        let mut row = Entry::new(component);
        row.target.kind = "bot";
        row.target.bot_alias = Some(alias);
        row.apply_native(observed);
        Some(row)
    }
}

impl ComponentInventory {
    pub fn new(pool: PgPool, host: Option<InventoryHost>) -> Self {
        Self { pool, host }
    }

    pub(crate) async fn linux_upgrade_entry(
        &self,
        identity: Uuid,
    ) -> Result<Option<Entry>, sqlx::Error> {
        Ok(self.linux_profile(identity).await?.map(|profile| {
            let [agent, _] = linux_entries(profile);
            agent
        }))
    }

    pub(crate) async fn linux_profile(
        &self,
        identity: Uuid,
    ) -> Result<Option<TerminalProfile>, sqlx::Error> {
        sqlx::query(&format!("{PROFILES} AND t.id=$1"))
            .bind(identity)
            .fetch_optional(&self.pool)
            .await?
            .map(TerminalProfile::decode)
            .transpose()
    }

    pub async fn list(
        &self,
        limit: usize,
        cursor: Option<Uuid>,
    ) -> Result<InventoryPage, sqlx::Error> {
        let limit = limit.clamp(1, 20);
        let (profiles, native) = tokio::join!(self.profiles(limit, cursor), async {
            match &self.host {
                Some(host) => host.observed(false).await.unwrap_or_default(),
                None => Vec::new(),
            }
        });
        let (profiles, next_cursor) = profiles?;
        Ok(assemble(native, profiles, next_cursor))
    }

    async fn profiles(
        &self,
        limit: usize,
        cursor: Option<Uuid>,
    ) -> Result<(Vec<TerminalProfile>, Option<Uuid>), sqlx::Error> {
        let statement = if cursor.is_some() {
            format!("{PROFILES} AND t.id > $2 ORDER BY t.id LIMIT $1")
        } else {
            format!("{PROFILES} ORDER BY t.id LIMIT $1")
        };
        let query = sqlx::query(&statement).bind((limit + 1) as i64);
        let query = if let Some(cursor) = cursor {
            query.bind(cursor)
        } else {
            query
        };
        let rows = query.fetch_all(&self.pool).await?;
        let overflow = rows.len() > limit;
        let profiles: Vec<_> = rows
            .into_iter()
            .take(limit)
            .map(TerminalProfile::decode)
            .collect::<Result<_, sqlx::Error>>()?;
        let next = if overflow {
            profiles.last().map(|row| row.terminal_id)
        } else {
            None
        };
        Ok((profiles, next))
    }
}

#[derive(Deserialize)]
pub(crate) struct NativeObservation {
    component: String,
    version: Option<String>,
    architecture: Option<String>,
    status: String,
    observed_at: Option<DateTime<Utc>>,
    image: Option<String>,
    image_id: Option<String>,
    source_identity: Option<String>,
    storage_layout: Option<StorageLayout>,
    runtime_version: Option<String>,
    #[serde(flatten)]
    qq: QqInventory,
}

impl NativeObservation {
    fn valid(&self) -> bool {
        let bounded = |value: &Option<String>, length| {
            value
                .as_ref()
                .is_none_or(|value| value.chars().count() <= length)
        };
        self.status.chars().count() <= 16
            && bounded(&self.version, 128)
            && bounded(&self.architecture, 32)
            && bounded(&self.image, 256)
            && bounded(&self.image_id, 71)
            && bounded(&self.source_identity, 64)
            && self.qq.valid(&self.component)
    }
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum QqMode {
    #[default]
    Direct,
    Pmhq,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct QqInventory {
    pub(crate) qq_identity: Option<QqIdentity>,
    pub(crate) qq_protocol_mode: QqMode,
    pub(crate) qq_quant_v1: bool,
    pub(crate) qq_freqtrade_v1: bool,
    pub(crate) qq_freqtrade_futures_v1: bool,
    pub(crate) qq_freqtrade_visual_v1: bool,
    pub(crate) qq_freqtrade_capital_v1: bool,
    pub(crate) qq_command_replies_v1: bool,
    pub(crate) qq_ai_v1: bool,
    pub(crate) qq_ai_personas_v1: bool,
    pub(crate) qq_ai_network_routes_v1: bool,
    pub(crate) qq_ai_group_reply_v1: bool,
    pub(crate) qq_ai_smart_reply_v1: bool,
    pub(crate) qq_comfy_drawing_v1: bool,
    qq_client_version: Option<String>,
    pmhq_version: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct QqIdentity {
    pub(crate) configured: bool,
    pub(crate) pending: bool,
    pub(crate) failed: bool,
    pub(crate) custom_name: bool,
    configuration_sha256: Option<String>,
}

impl QqInventory {
    pub(crate) fn valid(&self, key: &str) -> bool {
        let length_ok = |value: &Option<String>| {
            value
                .as_ref()
                .is_none_or(|value| value.chars().count() <= 64)
        };
        length_ok(&self.qq_client_version)
            && length_ok(&self.pmhq_version)
            && self.qq_identity.as_ref().is_none_or(|summary| {
                summary.configuration_sha256.as_ref().is_none_or(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
            })
            && (!self.qq_comfy_drawing_v1 || key == "qq-bot")
            && (!self.qq_ai_smart_reply_v1 || self.qq_ai_group_reply_v1)
            && (!self.qq_ai_group_reply_v1 || self.qq_ai_network_routes_v1)
            && (!self.qq_ai_network_routes_v1 || self.qq_ai_personas_v1)
            && (!self.qq_ai_personas_v1 || self.qq_ai_v1)
            && (!self.qq_ai_v1 || self.qq_command_replies_v1)
            && (!self.qq_command_replies_v1 || self.qq_freqtrade_capital_v1)
            && (!self.qq_freqtrade_capital_v1 || self.qq_freqtrade_visual_v1)
            && (!self.qq_freqtrade_visual_v1 || self.qq_freqtrade_futures_v1)
    }
}

#[derive(Clone)]
pub(crate) struct TerminalProfile {
    pub terminal_id: Uuid,
    pub display_name: String,
    pub service_status: String,
    pub agent_version: String,
    pub architecture: Option<String>,
    pub observed_at: Option<DateTime<Utc>>,
    pub details: Value,
    pub last_seen_at: Option<DateTime<Utc>>,
}

impl TerminalProfile {
    fn decode(row: sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            terminal_id: row.try_get("id")?,
            display_name: row.try_get("display_name")?,
            service_status: row.try_get("service_status")?,
            agent_version: row.try_get("agent_version")?,
            architecture: row.try_get("architecture")?,
            observed_at: row.try_get("observed_at")?,
            details: row.try_get("details")?,
            last_seen_at: row.try_get("last_seen_at")?,
        })
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum StorageLayout {
    Legacy,
    Bundle,
}

#[derive(Serialize)]
pub struct InventoryPage {
    items: Vec<Entry>,
    next_cursor: Option<Uuid>,
}

#[derive(Clone, Serialize)]
pub(crate) struct Entry {
    component: &'static str,
    upgrade_unit: &'static str,
    target: Target,
    display_name: String,
    pub(crate) version: Option<String>,
    pub(crate) architecture: Option<String>,
    pub(crate) status: &'static str,
    observed_at: Option<DateTime<Utc>>,
    image: Option<String>,
    image_id: Option<String>,
    pub(crate) source_identity: Option<String>,
    storage_layout: Option<StorageLayout>,
    reason: Option<()>,
    pub(crate) runtime_version: Option<String>,
    #[serde(flatten)]
    qq: QqInventory,
}

#[derive(Clone, Serialize)]
struct Target {
    kind: &'static str,
    terminal_id: Option<Uuid>,
    bot_alias: Option<Alias>,
}

impl Entry {
    fn new(component: &'static str) -> Self {
        Self {
            component,
            upgrade_unit: component,
            target: Target {
                kind: "platform",
                terminal_id: None,
                bot_alias: None,
            },
            display_name: component.into(),
            version: None,
            architecture: None,
            status: "unknown",
            observed_at: None,
            image: None,
            image_id: None,
            source_identity: None,
            storage_layout: None,
            reason: None,
            runtime_version: None,
            qq: QqInventory::default(),
        }
    }

    fn apply_native(&mut self, observed: NativeObservation) {
        self.status = match observed.status.as_str() {
            "healthy" => "healthy",
            "offline" => "offline",
            "unhealthy" => "unhealthy",
            _ => "unknown",
        };
        self.version = observed.version.filter(|s| valid_version(s));
        self.architecture = observed.architecture;
        self.observed_at = observed.observed_at;
        self.image = observed.image;
        self.image_id = observed.image_id;
        self.source_identity = observed.source_identity;
        self.storage_layout = observed.storage_layout;
        self.runtime_version = observed.runtime_version;
        self.qq = observed.qq;
    }
}

pub(crate) fn assemble(
    observed: Vec<NativeObservation>,
    profiles: Vec<TerminalProfile>,
    next_cursor: Option<Uuid>,
) -> InventoryPage {
    let mut native: std::collections::HashMap<_, _> = observed
        .into_iter()
        .filter(NativeObservation::valid)
        .map(|row| (row.component.clone(), row))
        .collect();
    let mut items = Vec::with_capacity(4 + profiles.len() * 2);
    for key in KEYS {
        let mut row = Entry::new(key);
        if let Some(observed) = native.remove(key) {
            row.apply_native(observed);
        }
        items.push(row);
    }
    items.extend(profiles.into_iter().flat_map(linux_entries));
    InventoryPage { items, next_cursor }
}

fn linux_entries(profile: TerminalProfile) -> [Entry; 2] {
    let maa = &profile.details["maa"];
    let version = maa["version"].as_str().filter(|v| valid_version(v));
    let mut agent = Entry::new("linux-terminal");
    agent.source_identity = Some(format!(
        "{:x}",
        Sha256::digest(format!(
            "{}|{}|{}",
            profile.terminal_id,
            profile.agent_version,
            version.unwrap_or("None")
        ))
    ));
    agent.target = Target {
        kind: "terminal",
        terminal_id: Some(profile.terminal_id),
        bot_alias: None,
    };
    agent.version = Some(profile.agent_version).filter(|v| valid_version(v));
    agent.architecture = profile.architecture.map(|arch| match arch.as_str() {
        "aarch64" => "arm64".into(),
        "x86_64" => "amd64".into(),
        _ => arch,
    });
    agent.display_name = profile.display_name;
    agent.observed_at = profile.observed_at;
    agent.status = if profile.service_status == "online" {
        "healthy"
    } else {
        "offline"
    };
    // The persisted heartbeat travels with the profile. The inventory's
    // observed_at field is the capability snapshot time.
    let _ = profile.last_seen_at;
    let mut engine = agent.clone();
    engine.component = "maa";
    engine.version = version.map(str::to_owned);
    if engine.status == "healthy" {
        engine.status = match (maa["available"].as_bool(), maa["execution_ready"].as_bool()) {
            (Some(true), Some(true)) => "healthy",
            (Some(false), _) | (_, Some(false)) => "unhealthy",
            _ => "unknown",
        };
    }
    [agent, engine]
}

pub(crate) fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 128
        && version.as_bytes()[0].is_ascii_alphanumeric()
        && version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
}
