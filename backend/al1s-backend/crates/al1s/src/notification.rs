pub(crate) mod channels;
pub(crate) mod enqueue;
mod evidence;
pub(crate) mod management;
pub(crate) mod queries;
mod repository;
pub(crate) mod review;
mod transport;

use std::{sync::Arc, time::Duration};

use chrono::{TimeDelta, Utc};
use reqwest::Client;
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use url::Url;
use uuid::Uuid;

use self::repository::{Delivery, Outcome};
use crate::retained_logs::{Level, LocalLog};
use crate::secret_cipher::SecretCipher;
use crate::storage::Storage;

pub(crate) enum ApiError {
    External(u16, &'static str, &'static str),
    Unauthorized(&'static str, &'static str),
    Invalid(&'static str, &'static str),
    InvalidDetail(&'static str, String),
    Conflict(&'static str, &'static str),
    ConflictDetail(&'static str, String),
    Forbidden(&'static str, &'static str),
    Missing(&'static str, &'static str),
    Gone(&'static str, &'static str),
    Database(sqlx::Error),
    Incomplete,
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

pub(crate) struct Config {
    pub(crate) cipher: Arc<SecretCipher>,
    origin: String,
    client: Client,
}

impl Config {
    pub(crate) fn new(key: &str, origin: &str) -> Result<Self, &'static str> {
        Ok(Self {
            cipher: Arc::new(SecretCipher::new(key)?),
            origin: public_origin(origin)?,
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(Duration::from_secs(20))
                .user_agent("AL1S/0.1")
                .build()
                .map_err(|_| "cannot build notification HTTP client")?,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Failure {
    kind: &'static str,
    code: &'static str,
    retryable: bool,
}

impl Failure {
    fn adapter(code: &'static str, retryable: bool) -> Self {
        Self {
            kind: "NotificationAdapterError",
            code,
            retryable,
        }
    }
    fn unavailable(kind: &'static str) -> Self {
        Self {
            kind,
            code: "adapter_unavailable",
            retryable: true,
        }
    }
}

struct Message<'a> {
    delivery: &'a Delivery,
    title: &'static str,
    body: String,
    secret: Option<String>,
    image: Option<Vec<u8>>,
}

fn public_origin(value: &str) -> Result<String, &'static str> {
    if value.chars().any(|c| c < ' ' || c == '\u{7f}') {
        return Err("AL1S_PLATFORM_PUBLIC_URL contains control characters");
    }
    let value = value.trim().trim_end_matches('/');
    if value.is_empty() {
        return Ok(String::new());
    }
    let url = Url::parse(value).map_err(|_| "invalid AL1S_PLATFORM_PUBLIC_URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
        || value.chars().any(char::is_whitespace)
    {
        return Err("AL1S_PLATFORM_PUBLIC_URL must be an HTTP(S) origin without credentials");
    }
    Ok(value.to_owned())
}

fn title(template: &str) -> Option<&'static str> {
    match template {
        "conditional_skip.v1" => Some("条件跳过"),
        "script_failure.v1" => Some("脚本执行失败"),
        "storage_low.v1" => Some("存储空间不足"),
        "terminal_alert.v1" => Some("终端异常"),
        "operation_failure.v1" => Some("后台操作失败"),
        "test.v1" => Some("AL-1S 测试通知"),
        "forward.v1" => Some("消息转发"),
        _ => None,
    }
}

async fn send(pool: &PgPool, storage: &Storage, config: &Config, delivery: &Delivery) -> Outcome {
    let attempt = async {
        let secret = if let (Some(cipher), Some(key)) = (&delivery.secret, &delivery.secret_key) {
            Some(
                config
                    .cipher
                    .decrypt(cipher, key)
                    .map_err(|_| Failure::unavailable("SecretUnavailableError"))?,
            )
        } else {
            None
        };
        let title = title(&delivery.template)
            .ok_or_else(|| Failure::adapter("template_not_supported", false))?;
        let mut body = delivery.payload["summary"]
            .as_str()
            .unwrap_or(title)
            .to_owned();
        let mut image = None;
        if delivery.kind == "qq" && delivery.template == "conditional_skip.v1" {
            match evidence::read(pool, storage, &delivery.payload).await {
                Ok(evidence::Evidence::Pending) => return Ok(Outcome::WaitingForEvidence),
                Ok(evidence::Evidence::Image(bytes)) => image = Some(bytes),
                Ok(evidence::Evidence::Unavailable) => {
                    body.push_str("\n触发截图未生成、已清理或不可用，请查看任务详情。")
                }
                Err(error) => return Err(error),
            }
        }
        if !config.origin.is_empty()
            && matches!(
                delivery.template.as_str(),
                "script_failure.v1" | "conditional_skip.v1"
            )
            && let Some(task) = identity(&delivery.payload, "task_id")
        {
            body.push_str(&format!(
                "\n任务详情：{}/tasks/history?task_id={task}",
                config.origin
            ));
        }
        if delivery.template == "forward.v1" {
            let review = identity(&delivery.payload, "review_id")
                .ok_or_else(|| Failure::unavailable("ValueError"))?;
            body = review::sending_body(pool, &config.cipher, review).await?;
        }
        let provider = transport::send(
            pool,
            config,
            &Message {
                delivery,
                title,
                body,
                secret,
                image,
            },
        )
        .await?;
        Ok(Outcome::Sent(provider))
    }
    .await;
    match attempt {
        Ok(outcome) => outcome,
        Err(Failure {
            kind,
            code,
            retryable,
        }) => Outcome::Failed {
            kind,
            code,
            retryable,
        },
    }
}

fn identity(payload: &Value, key: &str) -> Option<Uuid> {
    payload.get(key)?.as_str()?.parse().ok()
}

pub(crate) async fn run(
    pool: PgPool,
    storage: Storage,
    config: Config,
    interval: Duration,
    mut ready: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
    logs: mpsc::Sender<LocalLog>,
) {
    let started = tokio::select! {
        _=stop.changed()=>false,
        result=ready.wait_for(|ready|*ready)=>result.is_ok(),
    };
    if !started {
        if !*stop.borrow() {
            let _ = stop.changed().await;
        }
        return;
    }
    let worker = format!("notifications-{}", Uuid::new_v4());
    let mut maintenance_at = Instant::now();
    let mut reviews = review::Maintenance::default();
    while !*stop.borrow() {
        if Instant::now() >= maintenance_at {
            if reviews.run(&pool, &config.cipher).await.is_err() {
                log(&logs, Level::Error, "review_maintenance_failed".to_owned());
            }
            maintenance_at = Instant::now() + Duration::from_secs(10);
        }
        if *stop.borrow() {
            break;
        }
        match dispatch(&pool, &storage, &config, &worker, &stop).await {
            Ok(Some(stats)) => log(&logs, Level::Info, stats),
            Ok(None) => (),
            Err(_) => log(
                &logs,
                Level::Error,
                "notification_dispatch_cycle_failed".to_owned(),
            ),
        }
        tokio::select! {
            _=stop.changed()=>break,
            _=tokio::time::sleep(interval)=>(),
        }
    }
}

fn log(logs: &mpsc::Sender<LocalLog>, level: Level, message: String) {
    let _ = logs.try_send(LocalLog {
        occurred_at: Utc::now(),
        level,
        message,
    });
}

async fn dispatch(
    pool: &PgPool,
    storage: &Storage,
    config: &Config,
    worker: &str,
    stop: &watch::Receiver<bool>,
) -> Result<Option<String>, sqlx::Error> {
    let now = Utc::now();
    let items = repository::claim(pool, worker, now).await?;
    if items.is_empty() {
        return Ok(None);
    }
    let renew_period = Duration::from_secs(10);
    let mut renewal = interval_at(Instant::now() + renew_period, renew_period);
    renewal.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut valid_until = now + TimeDelta::seconds(30);
    let mut valid = true;
    let mut outcomes = Vec::new();
    for item in &items {
        if *stop.borrow() || !valid || Utc::now() >= valid_until {
            break;
        }
        let send = send(pool, storage, config, item);
        tokio::pin!(send);
        let outcome = loop {
            tokio::select! {
                outcome=&mut send=>break outcome,
                _=renewal.tick(),if valid=>{
                    let now=Utc::now();
                    valid=now<valid_until && repository::renew(pool,&items,worker,now).await.unwrap_or(false);
                    if valid { valid_until=now+TimeDelta::seconds(30); }
                }
            }
        };
        outcomes.push(item.settlement(outcome));
    }
    let (sent, failed, dead, deferred) =
        repository::settle(pool, &outcomes, worker, Utc::now()).await?;
    let stale = items.len() - sent - failed - dead - deferred;
    Ok(Some(format!(
        "notification_worker_cycle claimed={} sent={sent} failed={failed} dead_lettered={dead} stale={stale}",
        items.len()
    )))
}
