use std::collections::HashMap;
use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use crate::delivery::PermitSigner;
use crate::http::AdminSessions;
use crate::inventory::InventoryHost;
use crate::mqtt::{Broker, session::SessionConfig};
use crate::storage::Storage;

pub(super) struct Config {
    pub http: SocketAddr,
    pub udp: SocketAddr,
    pub logs: PathBuf,
    pub frontend: Option<PathBuf>,
    pub service: String,
    pub version: String,
    pub environment: String,
    pub admin: AdminSessions,
    pub browser_origins: Vec<String>,
    pub editor: crate::editor::Config,
    pub database: PgPool,
    pub storage: Storage,
    pub mqtt: Broker,
    pub mqtt_session: SessionConfig,
    pub notifications: crate::notification::Config,
    pub worker_interval: Duration,
    pub heartbeat_timeout: chrono::TimeDelta,
    pub timeout: Duration,
    pub component_host: Option<InventoryHost>,
    pub terminal_hosts: HashMap<Uuid, InventoryHost>,
    pub component_status_key: String,
    pub bot_control: Option<crate::bot_control::Ops>,
    pub bot_network: crate::bot_services::runtime::Network,
    pub bot_proxy: crate::bot_proxy::BotProxy,
    pub qq_runtime_version: String,
    pub qq_runtime_digest: String,
    pub permit_signer: PermitSigner,
}

fn setting(name: &str, default: &str) -> Result<String, &'static str> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(_) => Err("platform configuration must use UTF-8"),
    }
}

fn number(name: &'static str, default: &str, min: u32, max: u32) -> Result<u32, &'static str> {
    setting(name, default)?
        .parse()
        .ok()
        .filter(|value| (min..=max).contains(value))
        .ok_or(name)
}

fn flag(name: &'static str, default: &str) -> Result<bool, &'static str> {
    match setting(name, default)?.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(name),
    }
}

pub(super) fn timeout() -> Result<Duration, &'static str> {
    seconds("AL1S_PROBE_TIMEOUT_SECONDS", "2", 10.0)
}

pub(super) fn http_address() -> Result<SocketAddr, &'static str> {
    setting("AL1S_HTTP_ADDRESS", "0.0.0.0:8000")?
        .parse()
        .map_err(|_| "invalid HTTP address")
}

fn seconds(name: &'static str, default: &str, max: f64) -> Result<Duration, &'static str> {
    let value = setting(name, default)?
        .parse::<f64>()
        .ok()
        .filter(|n| *n > 0.0 && *n <= max)
        .ok_or(name)?;
    Ok(Duration::from_secs_f64(value))
}

pub(super) fn storage(timeout: Duration) -> Result<Storage, &'static str> {
    let storage = Storage::new(
        &setting("AL1S_S3_ENDPOINT_URL", "http://localhost:8333")?,
        setting("AL1S_S3_BUCKET", "al1s-platform")?,
        setting("AL1S_S3_ACCESS_KEY", "al1s-local")?,
        setting("AL1S_S3_SECRET_KEY", "change-me")?,
        timeout,
    )?;
    let public = setting("AL1S_S3_PUBLIC_ENDPOINT_URL", "")?;
    if public.is_empty() {
        Ok(storage)
    } else {
        storage.with_public_endpoint(&public)
    }
}

impl Config {
    pub fn from_env() -> Result<Self, &'static str> {
        let environment = setting("AL1S_ENVIRONMENT", "development")?;
        let bot_control_url = setting("AL1S_BOT_CONTROL_URL", "")?;
        let bot_control_token = setting("AL1S_BOT_CONTROL_TOKEN", "")?;
        if environment.eq_ignore_ascii_case("production") {
            for (name, minimum) in [
                ("AL1S_OFFLINE_PERMIT_SIGNING_KEY", 32),
                ("AL1S_NOTIFICATION_MASTER_KEY", 32),
                ("AL1S_MQTT_SESSION_SIGNING_KEY", 32),
                ("AL1S_S3_SECRET_KEY", 16),
                ("AL1S_MQTT_PASSWORD", 16),
                ("AL1S_MQTT_PUBLISHER_PASSWORD", 16),
            ] {
                if public_secret(&setting(name, "")?, minimum) {
                    return Err(name);
                }
            }
            if !bot_control_url.is_empty() && public_secret(&bot_control_token, 32) {
                return Err("AL1S_BOT_CONTROL_TOKEN");
            }
        }
        let timeout = timeout()?;
        let http = http_address()?;
        let udp = SocketAddr::from((
            [0, 0, 0, 0],
            number("AL1S_SYSLOG_PORT", "15144", 1, 65535)? as u16,
        ));
        let logs = setting("AL1S_LOG_DIRECTORY", "/var/lib/al1s-logs")?.into();
        let frontend = setting("AL1S_FRONTEND_DIRECTORY", "")?;
        let frontend = (!frontend.is_empty()).then(|| PathBuf::from(frontend));
        let origins = setting(
            "AL1S_CORS_ORIGINS",
            "http://localhost:8180,http://localhost:5173",
        )?;
        let public_url = setting("AL1S_PLATFORM_PUBLIC_URL", "")?;
        let browser_origins: Vec<String> = origins
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
        let notification_key = setting(
            "AL1S_NOTIFICATION_MASTER_KEY",
            "change-me-notification-master-key-at-least-32-bytes",
        )?;
        let admin = AdminSessions::new(
            &setting("AL1S_ADMIN_PASSWORD", "")?,
            flag("AL1S_ADMIN_COOKIE_SECURE", "true")?,
            origins
                .split(',')
                .map(str::trim)
                .chain(std::iter::once(public_url.trim_end_matches('/')))
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect(),
        );
        let database = database()?;
        let component_host = setting("AL1S_COMPONENT_HOST", "")?;
        let component_status_key = setting(
            "AL1S_MQTT_SESSION_SIGNING_KEY",
            "change-me-mqtt-session-signing-key-at-least-32-bytes",
        )?;
        Ok(Self {
            http,
            udp,
            logs,
            frontend,
            service: setting("AL1S_SERVICE_NAME", "al1s-platform-backend")?,
            version: setting("AL1S_SERVICE_VERSION", env!("CARGO_PKG_VERSION"))?,
            environment,
            admin,
            browser_origins,
            editor: crate::editor::Config::new(
                &notification_key,
                &setting("AL1S_EDITOR_RELAY_ORIGINS", "")?,
                &setting("AL1S_EDITOR_RELAY_CA_FILE", "")?,
            )?,
            database,
            storage: storage(timeout)?,
            mqtt: Broker {
                host: setting("AL1S_MQTT_HOST", "localhost")?,
                port: number("AL1S_MQTT_PORT", "1883", 1, 65535)? as u16,
                transport: Broker::transport(flag("AL1S_MQTT_TLS_ENABLED", "false")?)?,
                timeout,
                admin: (
                    setting("AL1S_MQTT_USERNAME", "al1s-admin")?,
                    setting("AL1S_MQTT_PASSWORD", "change-me")?,
                ),
                publisher: (
                    setting("AL1S_MQTT_PUBLISHER_USERNAME", "al1s-platform-publisher")?,
                    setting("AL1S_MQTT_PUBLISHER_PASSWORD", "change-me-publisher")?,
                ),
            },
            worker_interval: seconds("AL1S_WORKER_INTERVAL_SECONDS", "1", 3600.0)?,
            heartbeat_timeout: chrono::TimeDelta::seconds(i64::from(number(
                "AL1S_TERMINAL_HEARTBEAT_TIMEOUT_SECONDS",
                "90",
                30,
                3600,
            )?)),
            mqtt_session: SessionConfig::new(
                setting("AL1S_MQTT_PUBLIC_HOST", "localhost")?,
                number("AL1S_MQTT_PUBLIC_PORT", "1883", 1, 65535)? as u16,
                flag("AL1S_MQTT_PUBLIC_TLS_ENABLED", "false")?,
                component_status_key.clone(),
                number("AL1S_MQTT_SESSION_TTL_SECONDS", "3600", 301, 86400)?,
            )?,
            notifications: crate::notification::Config::new(&notification_key, &public_url)?,
            bot_control: crate::bot_control::Ops::new(&bot_control_url, &bot_control_token),
            bot_network: crate::bot_services::runtime::Network::new(&setting(
                "AL1S_LLBOT_WEBUI_URL",
                "",
            )?)?,
            qq_runtime_version: setting("AL1S_QQ_RUNTIME_VERSION", "")?,
            bot_proxy: crate::bot_proxy::BotProxy::new(
                &setting("AL1S_MEME_BACKEND_URL", "")?,
                &setting("AL1S_MEME_QQ_BACKEND_URL", "")?,
                &setting("AL1S_MEME_BACKEND_TOKEN", "")?,
            )?,
            qq_runtime_digest: setting("AL1S_QQ_RUNTIME_ARTIFACT_DIGEST", "")?,
            timeout,
            permit_signer: PermitSigner::new(
                setting(
                    "AL1S_OFFLINE_PERMIT_SIGNING_KEY",
                    "change-me-offline-permit-signing-key-at-least-32-bytes",
                )?,
                number("AL1S_OFFLINE_PERMIT_TTL_SECONDS", "86400", 1, u32::MAX)?,
            )?,
            component_host: if !component_host.is_empty() {
                #[derive(serde::Deserialize)]
                struct Host {
                    url: String,
                    token: String,
                    ca_file: Option<PathBuf>,
                }
                let host: Host = serde_json::from_str(&component_host)
                    .map_err(|_| "invalid component host configuration")?;
                let ca = host
                    .ca_file
                    .map(std::fs::read)
                    .transpose()
                    .map_err(|_| "cannot read component host CA file")?;
                Some(InventoryHost::new(&host.url, host.token, ca.as_deref())?)
            } else {
                None
            },
            component_status_key,
            terminal_hosts: crate::terminal_maintenance::TerminalMaintenance::connections(
                &setting("AL1S_HOST_MANAGERS", "{}")?,
            )?,
        })
    }
}

fn public_secret(value: &str, minimum: usize) -> bool {
    let lowered = value.to_ascii_lowercase();
    value.len() < minimum
        || ["change-me", "replace-", "al1s-local-"]
            .iter()
            .any(|prefix| lowered.starts_with(prefix))
        || lowered.contains("-local-change-me")
}

fn database() -> Result<PgPool, &'static str> {
    let database_url = setting(
        "AL1S_DATABASE_URL",
        "postgresql+psycopg://al1s:change-me@localhost:5432/al1s",
    )?;
    let timeout = seconds("AL1S_DATABASE_POOL_TIMEOUT_SECONDS", "1", 10.0)?;
    let pool = number("AL1S_DATABASE_POOL_SIZE", "5", 1, 100)?;
    let overflow = number("AL1S_DATABASE_MAX_OVERFLOW", "5", 0, 100)?;
    let options = database_url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse::<PgConnectOptions>()
        .map_err(|_| "invalid database URL")?
        .options([
            (
                "statement_timeout",
                number("AL1S_DATABASE_STATEMENT_TIMEOUT_MS", "5000", 1, 60000)?,
            ),
            (
                "lock_timeout",
                number("AL1S_DATABASE_LOCK_TIMEOUT_MS", "1000", 1, 10000)?,
            ),
            (
                "idle_in_transaction_session_timeout",
                number(
                    "AL1S_DATABASE_IDLE_TRANSACTION_TIMEOUT_MS",
                    "15000",
                    1,
                    120000,
                )?,
            ),
        ]);
    Ok(PgPoolOptions::new()
        .max_connections(pool + overflow)
        .acquire_timeout(timeout)
        .connect_lazy_with(options))
}
