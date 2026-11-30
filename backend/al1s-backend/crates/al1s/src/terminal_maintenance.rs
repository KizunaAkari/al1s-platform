use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures_util::{StreamExt, stream};
use regex::Regex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval};
use uuid::Uuid;

use crate::{
    inventory::InventoryHost,
    linux_releases::LinuxReleases,
    notification::ApiError,
    retained_logs::{Level, LocalLog},
};

mod repository;

const NOT_FOUND: ApiError = ApiError::Missing(
    "maintenance_command_not_found",
    "Maintenance Command not found",
);
const UNKNOWN: ApiError = ApiError::External(
    503,
    "host_management_unreachable_or_unknown",
    "Management channel unavailable; submitted command result may be unknown",
);
const UNCONFIGURED: ApiError = ApiError::External(
    503,
    "host_management_not_configured",
    "Independent host management is not configured",
);
const IDENTITY: ApiError = ApiError::Conflict(
    "host_identity_changed",
    "Refresh host identity before restarting",
);

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    RestartContainer,
    RestartHost,
    UpgradeContainer,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::RestartContainer => "restart_container",
            Self::RestartHost => "restart_host",
            Self::UpgradeContainer => "upgrade_container",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Pending,
    Accepted,
    Executing,
    Recovering,
    Succeeded,
    Refused,
    Expired,
    ResponseTimeout,
    RecoveryTimeout,
    Failed,
    Cancelled,
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Executing => "executing",
            Self::Recovering => "recovering",
            Self::Succeeded => "succeeded",
            Self::Refused => "refused",
            Self::Expired => "expired",
            Self::ResponseTimeout => "response_timeout",
            Self::RecoveryTimeout => "recovery_timeout",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn active(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::Accepted | Self::Executing | Self::Recovering
        )
    }

    fn failed(self) -> bool {
        matches!(
            self,
            Self::Refused
                | Self::Expired
                | Self::ResponseTimeout
                | Self::RecoveryTimeout
                | Self::Failed
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Command {
    pub(crate) command_id: Uuid,
    pub(crate) action: Action,
    pub(crate) expires_at: f64,
    pub(crate) confirm_interrupt: bool,
    pub(crate) expected_boot_id: String,
    pub(crate) expected_container_id: String,
    pub(crate) expected_container_started_at: String,
    pub(crate) confirmed_upgrade_id: Option<String>,
    pub(crate) release_id: Option<Uuid>,
}

impl Command {
    pub(crate) fn valid(&self, action_upgrade: bool) -> bool {
        self.confirm_interrupt
            && self.expires_at > 0.0
            && self.expires_at <= 253402300799.0
            && (self.action == Action::UpgradeContainer) == action_upgrade
            && self.release_id.is_some() == action_upgrade
            && !self.expected_boot_id.is_empty()
            && fields_fit(
                &[
                    &self.expected_boot_id,
                    &self.expected_container_id,
                    &self.expected_container_started_at,
                ],
                64,
            )
            && self
                .confirmed_upgrade_id
                .as_deref()
                .is_none_or(valid_deployment)
    }

    fn body(&self, hash: bool) -> Value {
        let mut body = json!(self);
        body.as_object_mut()
            .expect("command object")
            .retain(|key, value| !value.is_null() || (!hash && key == "confirmed_upgrade_id"));
        body
    }

    pub(crate) fn request_hash(&self) -> String {
        format!(
            "{:x}",
            Sha256::digest(self.body(true).to_string().as_bytes())
        )
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Health {
    pub(crate) boot_id: String,
    pub(crate) container_id: String,
    pub(crate) container_started_at: String,
    pub(crate) healthy: bool,
    #[serde(default)]
    pub(crate) upgrade_in_progress: bool,
    pub(crate) unresolved_upgrade_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Logs {
    observed_at: DateTime<Utc>,
    lines: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryInput {
    pub(crate) deployment_id: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Recovery {
    pub(crate) deployment_id: String,
    pub(crate) resolved: bool,
    pub(crate) status: Option<RecoveryState>,
    reason: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecoveryState {
    Succeeded,
    Failed,
    RolledBack,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cancel {
    command_id: Uuid,
    pub(crate) version: i32,
}

#[derive(Deserialize)]
struct RemoteCommand {
    command_id: Uuid,
    action: Action,
    state: State,
    accepted_at: f64,
    started_at: Option<f64>,
    expires_at: f64,
    error_code: Option<String>,
    version: i32,
    late_state: Option<State>,
    release_id: Option<Uuid>,
}

impl RemoteCommand {
    fn valid(&self, id: Uuid) -> bool {
        self.command_id == id
            && !matches!(self.state, State::Pending | State::ResponseTimeout)
            && (0.0..=253402300799.0).contains(&self.accepted_at)
            && self
                .started_at
                .is_none_or(|value| (0.0..=253402300799.0).contains(&value))
            && self.expires_at > 0.0
            && self.expires_at <= 253402300799.0
            && self.version >= 1
            && self
                .error_code
                .as_deref()
                .is_none_or(|value| fields_fit(&[value], 64))
            && self.late_state.is_none_or(|value| {
                matches!(value, State::Succeeded | State::Failed | State::Cancelled)
            })
    }
}

#[derive(Deserialize)]
pub(crate) struct Record {
    id: Uuid,
    terminal_id: Uuid,
    action: Action,
    release_id: Option<Uuid>,
    request_hash: String,
    pub(crate) state: State,
    submitted_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    pub(crate) completed_at: Option<DateTime<Utc>>,
    pub(crate) error_code: Option<String>,
    remote_version: i32,
    pub(crate) late_state: Option<State>,
    late_observed_at: Option<DateTime<Utc>>,
}

impl Record {
    pub(crate) fn wire(self) -> Value {
        let can_cancel = self.state == State::Accepted
            || (self.state == State::Executing
                && self.action == Action::UpgradeContainer
                && self.error_code.as_deref() == Some("upgrade_downloading"));
        json!({
            "command_id":self.id,"action":self.action,"state":self.state,
            "accepted_at":epoch(self.submitted_at),"expires_at":epoch(self.expires_at),
            "started_at":self.started_at.map(epoch),"error_code":self.error_code,"version":self.remote_version,
            "late_state":self.late_state,"release_id":self.release_id,"can_cancel":can_cancel,
            "cancel_unavailable_reason":if can_cancel {None} else {Some("command_not_in_cancellable_phase")}
        })
    }
}

#[derive(Clone)]
pub(crate) struct TerminalMaintenance {
    pool: PgPool,
    pub(crate) releases: LinuxReleases,
    connections: Arc<HashMap<Uuid, InventoryHost>>,
}

impl TerminalMaintenance {
    pub(crate) fn new(
        pool: PgPool,
        releases: LinuxReleases,
        connections: HashMap<Uuid, InventoryHost>,
    ) -> Self {
        Self {
            pool,
            releases,
            connections: Arc::new(connections),
        }
    }

    pub(crate) fn connections(value: &str) -> Result<HashMap<Uuid, InventoryHost>, &'static str> {
        #[derive(Deserialize)]
        struct Connection {
            url: String,
            token: String,
            ca_file: Option<PathBuf>,
        }
        let values: HashMap<Uuid, Connection> = serde_json::from_str(value)
            .map_err(|_| "invalid terminal host manager configuration")?;
        values
            .into_iter()
            .map(|(terminal, config)| {
                let ca = config
                    .ca_file
                    .map(std::fs::read)
                    .transpose()
                    .map_err(|_| "cannot read terminal host manager CA file")?;
                InventoryHost::new(&config.url, config.token, ca.as_deref())
                    .map(|host| (terminal, host))
            })
            .collect()
    }

    pub(crate) fn available(&self, terminal: Uuid) -> bool {
        self.connections.contains_key(&terminal)
    }

    pub(crate) async fn require_linux(&self, terminal: Uuid) -> Result<(), ApiError> {
        match sqlx::query_scalar::<_, String>(
            "SELECT terminal_type::text FROM terminals WHERE id=$1 AND deleted_at IS NULL",
        )
        .bind(terminal)
        .fetch_optional(&self.pool)
        .await?
        .as_deref()
        {
            Some("linux") => Ok(()),
            Some(_) => Err(ApiError::Invalid(
                "linux_terminal_required",
                "Linux terminal required",
            )),
            None => Err(ApiError::Missing(
                "terminal_not_found",
                "Terminal not found",
            )),
        }
    }

    pub(crate) async fn authorize_host(
        &self,
        terminal: Uuid,
        credential: &str,
    ) -> Result<(), ApiError> {
        if !self
            .connections
            .get(&terminal)
            .is_some_and(|host| host.authenticates(credential))
        {
            return Err(ApiError::Unauthorized(
                "invalid_host_credential",
                "Host credential is invalid",
            ));
        }
        self.require_linux(terminal).await
    }

    pub(crate) async fn health(&self, terminal: Uuid) -> Result<Health, ApiError> {
        let value: Health = self.request(terminal, "v1/health", None).await?;
        if value.boot_id.is_empty()
            || !fields_fit(
                &[
                    &value.boot_id,
                    &value.container_id,
                    &value.container_started_at,
                ],
                64,
            )
            || value
                .unresolved_upgrade_id
                .as_deref()
                .is_some_and(|id| !valid_deployment(id))
        {
            return Err(UNKNOWN);
        }
        Ok(value)
    }

    pub(crate) async fn logs(&self, terminal: Uuid) -> Result<Value, ApiError> {
        self.require_linux(terminal).await?;
        let value: Logs = self.request(terminal, "v1/logs", None).await?;
        if value.lines.len() > 100 || value.lines.iter().any(|line| line.chars().count() > 1000) {
            return Err(UNKNOWN);
        }
        Ok(json!(value))
    }

    pub(crate) async fn recover(
        &self,
        terminal: Uuid,
        input: RecoveryInput,
    ) -> Result<Recovery, ApiError> {
        self.require_linux(terminal).await?;
        let expected = input.deployment_id.clone();
        let value: Recovery = self
            .request(terminal, "v1/upgrades/recover", Some(json!(input)))
            .await?;
        if value.deployment_id != expected
            || value
                .reason
                .as_deref()
                .is_some_and(|value| value.chars().count() > 100)
        {
            return Err(UNKNOWN);
        }
        Ok(value)
    }

    pub(crate) async fn submit(
        &self,
        terminal: Uuid,
        command: Command,
    ) -> Result<Record, ApiError> {
        self.require_linux(terminal).await?;
        if let Some(release) = command.release_id {
            self.releases.published(release).await?;
        }
        let digest = command.request_hash();
        if let Some(record) = self.find(terminal, command.command_id).await? {
            if record.request_hash != digest {
                return Err(ApiError::Conflict(
                    "command_identity_conflict",
                    "Command identity changed",
                ));
            }
            return Ok(record);
        }
        let now = Utc::now();
        let expires = from_epoch(command.expires_at).ok_or(ApiError::Invalid(
            "command_deadline_invalid",
            "Command deadline is invalid",
        ))?;
        if expires <= now || expires > now + TimeDelta::minutes(10) {
            return Err(ApiError::Conflict(
                "command_deadline_invalid",
                "Command deadline is invalid",
            ));
        }
        let health = self.health(terminal).await?;
        if health.upgrade_in_progress {
            return Err(ApiError::Conflict(
                "upgrade_in_progress",
                "Upgrade is still executing",
            ));
        }
        if command.action == Action::UpgradeContainer && health.unresolved_upgrade_id.is_some() {
            return Err(ApiError::Conflict(
                "previous_upgrade_unresolved",
                "Resolve the previous upgrade first",
            ));
        }
        if health.unresolved_upgrade_id != command.confirmed_upgrade_id {
            return Err(ApiError::Conflict(
                "upgrade_risk_confirmation_required",
                "Confirm the current unresolved upgrade risk",
            ));
        }
        if health.boot_id != command.expected_boot_id
            || health.container_id != command.expected_container_id
            || health.container_started_at != command.expected_container_started_at
        {
            return Err(IDENTITY);
        }
        let (record, created) = self
            .reserve(terminal, &command, &digest, now, expires)
            .await?;
        if !created {
            return Ok(record);
        }
        let remote = self
            .command(
                terminal,
                command.command_id,
                "v1/commands",
                Some(command.body(false)),
            )
            .await;
        let refused = matches!(remote, Err(ApiError::External(409, _, _)));
        self.observe(terminal, record.id, Utc::now(), remote.ok(), refused)
            .await
    }

    pub(crate) async fn get(&self, terminal: Uuid, id: Uuid) -> Result<Record, ApiError> {
        self.observe(terminal, id, Utc::now(), None, false).await
    }

    pub(crate) async fn latest(&self, terminal: Uuid) -> Result<Value, ApiError> {
        self.require_linux(terminal).await?;
        let id = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM maa_maintenance_commands WHERE terminal_id=$1 ORDER BY submitted_at DESC,id DESC LIMIT 1",
        ).bind(terminal).fetch_optional(&self.pool).await?;
        let item = match id {
            Some(id) => Some(self.get(terminal, id).await?.wire()),
            None => None,
        };
        Ok(json!({"item":item}))
    }

    pub(crate) async fn cancel(&self, terminal: Uuid, input: Cancel) -> Result<Value, ApiError> {
        self.require_linux(terminal).await?;
        let current = self.get(terminal, input.command_id).await?;
        if current.state == State::Cancelled {
            return Ok(current.wire());
        }
        let cancellable = current.state == State::Accepted
            || (current.state == State::Executing
                && current.action == Action::UpgradeContainer
                && matches!(
                    current.error_code.as_deref(),
                    Some("upgrade_downloading" | "upgrade_cancel_requested")
                ));
        if !cancellable || current.remote_version != input.version {
            return Err(ApiError::Conflict(
                "maintenance_not_cancellable",
                "Refresh command state",
            ));
        }
        let remote = self
            .command(
                terminal,
                input.command_id,
                "v1/commands/cancel",
                Some(json!(input)),
            )
            .await?;
        Ok(self
            .observe(terminal, input.command_id, Utc::now(), Some(remote), false)
            .await?
            .wire())
    }

    pub(crate) async fn impact(&self, terminal: Uuid) -> Result<Value, ApiError> {
        self.require_linux(terminal).await?;
        let mut rows = sqlx::query_scalar::<_, Value>(
            "SELECT jsonb_build_object('execution_id',e.id,'task_request_id',e.task_request_id,'name',t.name,'status',e.status)
             FROM executions e JOIN task_requests t ON t.id=e.task_request_id
             WHERE e.terminal_id=$1 AND e.status IN ('waiting','queued','running')
             ORDER BY e.created_at,e.id LIMIT 101",
        ).bind(terminal).fetch_all(&self.pool).await?;
        let truncated = rows.len() > 100;
        rows.truncate(100);
        Ok(json!({"items":rows,"truncated":truncated}))
    }

    pub(crate) async fn poll_command(&self, terminal: Uuid, id: Uuid) -> Result<Record, ApiError> {
        let remote = self
            .command(terminal, id, &format!("v1/commands/{id}"), None)
            .await
            .ok();
        self.observe(terminal, id, Utc::now(), remote, false).await
    }

    pub(crate) async fn run(
        self,
        mut ready: watch::Receiver<bool>,
        mut shutdown: watch::Receiver<bool>,
        logs: mpsc::Sender<LocalLog>,
    ) {
        if !tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => false,
            ready = ready.wait_for(|start| *start) => ready.is_ok(),
        } {
            return;
        }
        let mut ticks = interval(Duration::from_secs(5));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => return,
                _ = ticks.tick() => {}
            }
            let batch = async {
                let due = self.due().await?;
                let service = &self;
                let logger = &logs;
                stream::iter(due)
                    .for_each_concurrent(4, |(terminal, id)| async move {
                        if service.poll_command(terminal, id).await.is_err() {
                            warn(logger);
                        }
                    })
                    .await;
                Ok::<_, sqlx::Error>(())
            };
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => return,
                result = batch => if result.is_err() { warn(&logs); }
            }
        }
    }

    async fn command(
        &self,
        terminal: Uuid,
        id: Uuid,
        path: &str,
        body: Option<Value>,
    ) -> Result<RemoteCommand, ApiError> {
        let receipt: RemoteCommand = self.request(terminal, path, body).await?;
        if !receipt.valid(id) {
            return Err(UNKNOWN);
        }
        Ok(receipt)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        terminal: Uuid,
        path: &str,
        body: Option<Value>,
    ) -> Result<T, ApiError> {
        let connection = self.connections.get(&terminal).ok_or(UNCONFIGURED)?;
        let timeout = if path == "v1/upgrades/recover" {
            75
        } else {
            15
        };
        connection
            .request_bounded(path, body, Duration::from_secs(timeout), 16384)
            .await
            .map_err(|status| match status {
                Some(status) => ApiError::External(
                    if matches!(status, 404 | 409) {
                        status
                    } else {
                        502
                    },
                    "host_management_rejected",
                    "Host command rejected; refresh status before retry",
                ),
                None => UNKNOWN,
            })
    }
}

pub(crate) fn valid_deployment(value: &str) -> bool {
    static PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9._-]{0,99}\z").unwrap());
    PATTERN.is_match(value)
}

fn fields_fit(values: &[&str], max: usize) -> bool {
    values
        .iter()
        .all(|value| value.chars().count() <= max && !value.contains('\0'))
}

pub(crate) fn epoch(date: DateTime<Utc>) -> f64 {
    date.timestamp_micros() as f64 / 1_000_000.0
}

fn from_epoch(value: f64) -> Option<DateTime<Utc>> {
    (0.0..=253402300799.0)
        .contains(&value)
        .then(|| (value * 1_000_000.0).round() as i64)
        .and_then(DateTime::from_timestamp_micros)
}

fn warn(logs: &mpsc::Sender<LocalLog>) {
    let _ = logs.try_send(LocalLog {
        occurred_at: Utc::now(),
        level: Level::Warning,
        message: "terminal_maintenance_observation_unavailable".to_owned(),
    });
}
