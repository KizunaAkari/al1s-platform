use std::{sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval};
use uuid::Uuid;

use crate::bot_control::Alias;
use crate::component_releases::{Component, Releases};
use crate::inventory::InventoryHost;
use crate::notification::ApiError;
use crate::retained_logs::{Level, LocalLog};
use crate::terminal_maintenance::TerminalMaintenance;

mod linux;
mod preflight;
mod repository;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/linux_maintenance.rs"]
mod linux_tests;
#[cfg(test)]
#[path = "../../../../../automation-tests/rust/component_operations.rs"]
mod tests;

const MISSING: ApiError = ApiError::Missing(
    "component_operation_not_found",
    "Component Operation not found",
);
const IDENTITY: ApiError = ApiError::Conflict(
    "component_operation_identity_conflict",
    "Upgrade identity changed",
);
const ACTIVE_WORK: ApiError = ApiError::Conflict(
    "component_active_work",
    "Resolve active work or previous upgrade",
);
const TARGET_MISMATCH: ApiError = ApiError::Conflict(
    "component_target_mismatch",
    "Version target does not match component",
);

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum TargetKind {
    Platform,
    Terminal,
    Bot,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    kind: TargetKind,
    terminal_id: Option<Uuid>,
    bot_alias: Option<Alias>,
}

impl Target {
    pub(crate) fn valid(self) -> bool {
        (self.kind == TargetKind::Terminal) == self.terminal_id.is_some()
            && (self.kind == TargetKind::Bot) == self.bot_alias.is_some()
    }

    fn scope(self) -> String {
        match self.kind {
            TargetKind::Platform => "platform".to_owned(),
            TargetKind::Terminal => format!(
                "terminal:{}",
                self.terminal_id.expect("validated terminal target")
            ),
            TargetKind::Bot => format!(
                "bot:{}",
                self.bot_alias.expect("validated Bot target").name()
            ),
        }
    }

    fn matches(self, component: Component) -> bool {
        match component {
            Component::QqBot => self.bot_alias == Some(Alias::Qq),
            Component::DiscordBot => self.bot_alias == Some(Alias::Discord),
            Component::LinuxTerminal => self.kind == TargetKind::Terminal,
            _ => self.kind == TargetKind::Platform,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Upgrade {
    component: Component,
    target: Target,
    release_id: Uuid,
    expected_source: String,
    idempotency_key: String,
}

impl Upgrade {
    pub(crate) fn valid(&self) -> bool {
        self.target.valid()
            && ((self.target.kind == TargetKind::Bot)
                == matches!(self.component, Component::QqBot | Component::DiscordBot))
            && (self.target.kind != TargetKind::Bot || self.target.matches(self.component))
            && self.expected_source.len() == 64
            && self
                .expected_source
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && (1..=128).contains(&self.idempotency_key.chars().count())
            && !self.idempotency_key.contains('\0')
    }

    fn request_hash(&self) -> String {
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(self).expect("serializable upgrade request"))
        )
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Accepted,
    Preparing,
    Switching,
    Verifying,
    Succeeded,
    FailedSafe,
    #[default]
    Unknown,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Preparing => "preparing",
            Self::Switching => "switching",
            Self::Verifying => "verifying",
            Self::Succeeded => "succeeded",
            Self::FailedSafe => "failed_safe",
            Self::Unknown => "unknown",
        }
    }

    fn rank(self) -> Option<u8> {
        match self {
            Self::Accepted => Some(0),
            Self::Preparing => Some(1),
            Self::Switching => Some(2),
            Self::Verifying => Some(3),
            _ => None,
        }
    }

    fn final_state(self) -> bool {
        matches!(self, Self::Succeeded | Self::FailedSafe)
    }
}

#[derive(Deserialize, Serialize)]
struct Operation {
    operation_id: Uuid,
    component: Component,
    target: Target,
    release_id: Uuid,
    expected_source: String,
    state: State,
    stage: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    row_version: i32,
    error_code: Option<String>,
    recovery_point: Option<String>,
    status_token: Option<String>,
}

#[derive(Default, Deserialize)]
struct Receipt {
    operation_id: Option<Uuid>,
    #[serde(default)]
    state: State,
    stage: Option<String>,
    #[serde(default)]
    proof: bool,
    error_code: Option<String>,
    recovery_point: Option<String>,
}

impl Receipt {
    fn validate_transition(&self, current: State) -> Result<(), ApiError> {
        if self.state.final_state() && !self.proof {
            return Err(ApiError::Conflict(
                "component_result_unproven",
                "Upgrade result needs deployment evidence",
            ));
        }
        if current == State::Unknown && self.state.rank().is_some() {
            return Err(ApiError::Conflict(
                "component_result_unknown",
                "Reconcile actual deployment before continuing",
            ));
        }
        if let (Some(old), Some(new)) = (current.rank(), self.state.rank()) {
            if new < old {
                return Err(ApiError::Conflict(
                    "component_receipt_stale",
                    "Old upgrade receipt cannot replace current stage",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Operations {
    pool: PgPool,
    releases: Releases,
    terminals: TerminalMaintenance,
    host: Option<InventoryHost>,
    status_key: Arc<[u8]>,
}

impl Operations {
    pub(crate) fn new(
        pool: PgPool,
        releases: Releases,
        terminals: TerminalMaintenance,
        host: Option<InventoryHost>,
        status_fallback_key: &str,
    ) -> Self {
        let key = host
            .as_ref()
            .map_or(status_fallback_key.as_bytes(), InventoryHost::credential);
        Self {
            pool,
            releases,
            terminals,
            status_key: Arc::from(key),
            host,
        }
    }

    pub(crate) fn authenticates(&self, credential: &str) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.authenticates(credential))
    }

    pub(crate) async fn start(&self, input: Upgrade) -> Result<Value, ApiError> {
        let request_hash = input.request_hash();
        let scope = input.target.scope();
        let previous = {
            let mut connection = self.pool.acquire().await?;
            repository::find(
                &mut connection,
                &scope,
                &input.idempotency_key,
                &request_hash,
            )
            .await?
        };
        if let Some(previous) = previous {
            return Ok(self.with_status(previous));
        }

        // The reservation performs the active-work check under the admission
        // lock, after checking whether a concurrent replay already won.
        let preflight = self.check(input.target, input.release_id, false).await?;
        if preflight.component != input.component
            || preflight.expected_source != input.expected_source
        {
            return Err(ApiError::Conflict(
                "component_source_changed",
                "Source component changed; refresh preflight",
            ));
        }
        if let Some(reason) = preflight.reasons.first() {
            return Err(ApiError::Conflict(reason, "Upgrade preflight did not pass"));
        }
        let (operation, created) =
            repository::reserve(&self.pool, &input, &scope, &request_hash).await?;
        if !created {
            return Ok(self.with_status(operation));
        }
        let identity = operation.operation_id;
        let receipt = match (operation.target.terminal_id, &self.host) {
            (Some(terminal), _) => self.submit_terminal(&operation, terminal).await.ok(),
            (None, Some(host)) => {
                host.request("operations", Some(json!({"operation_id":identity})))
                    .await
            }
            (None, None) => None,
        }
        .unwrap_or_else(|| Receipt {
            stage: Some("submission_unconfirmed".to_owned()),
            error_code: Some("component_submission_unconfirmed".to_owned()),
            ..Receipt::default()
        });
        Ok(self.with_status(
            repository::settle(&self.pool, identity, receipt, Some(operation.row_version)).await?,
        ))
    }

    pub(crate) async fn list(
        &self,
        limit: i64,
        cursor: Option<Uuid>,
        alias: Option<Alias>,
    ) -> Result<Value, ApiError> {
        repository::list(&self.pool, limit, cursor, alias).await
    }

    pub(crate) async fn get(&self, identity: Uuid) -> Result<Value, ApiError> {
        Ok(self.with_status(repository::get(&self.pool, identity).await?))
    }

    pub(crate) async fn internal(&self, identity: Uuid) -> Result<Value, ApiError> {
        let operation = repository::get(&self.pool, identity).await?;
        let release = self.releases.get(operation.release_id).await?;
        Ok(json!({"operation":operation,"release":release.into_wire()}))
    }

    pub(crate) async fn reconcile(&self, identity: Uuid) -> Result<Value, ApiError> {
        let current = repository::get(&self.pool, identity).await?;
        if current.state.final_state() {
            return Ok(self.with_status(current));
        }
        let receipt = if let Some(terminal) = current.target.terminal_id {
            self.reconcile_terminal(&current, terminal).await?
        } else {
            let host = self.host.as_ref().ok_or(ApiError::Conflict(
                "component_host_unconfigured",
                "Component executor is unavailable",
            ))?;
            let path = format!("operations/{identity}/reconcile");
            host.request(&path, Some(json!({})))
                .await
                .ok_or(ApiError::Incomplete)?
        };
        Ok(self.with_status(repository::settle(&self.pool, identity, receipt, None).await?))
    }

    fn with_status(&self, mut operation: Operation) -> Value {
        let until = (Utc::now() + TimeDelta::minutes(45)).timestamp();
        let mut payload =
            format!("component-status-v1:{}:{until}", operation.operation_id).into_bytes();
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.status_key).expect("HMAC accepts any key length");
        mac.update(&payload);
        payload.push(b'.');
        payload.extend_from_slice(&mac.finalize().into_bytes());
        operation.status_token = Some(URL_SAFE_NO_PAD.encode(payload));
        json!(operation)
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
            result = ready.wait_for(|start| *start) => result.is_ok(),
        } {
            return;
        }
        let mut ticks = interval(Duration::from_secs(2));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => break,
                _ = ticks.tick() => {}
            }
            let rows = match repository::active(&self.pool, self.host.is_some()).await {
                Ok(rows) => rows,
                Err(_) => {
                    warn(&logs, "component_monitor_unavailable");
                    continue;
                }
            };
            for sqlx::types::Json(operation) in rows {
                let identity = operation.operation_id;
                let observation = async {
                    match (operation.target.terminal_id, &self.host) {
                        (Some(terminal), _) => {
                            self.observe_terminal(&operation, terminal).await.ok()
                        }
                        (None, Some(host)) => {
                            host.request::<Receipt>(&format!("operations/{identity}"), None)
                                .await
                        }
                        (None, None) => None,
                    }
                };
                let receipt = tokio::select! {
                    biased;
                    _ = shutdown.wait_for(|stop| *stop) => return,
                    receipt = observation => receipt,
                };
                let receipt = match receipt {
                    Some(receipt)
                        if receipt.stage.as_deref() == Some("not_received")
                            && Utc::now() - operation.created_at < TimeDelta::seconds(30) =>
                    {
                        continue;
                    }
                    Some(receipt) => receipt,
                    None if Utc::now() - operation.created_at >= TimeDelta::minutes(30) => {
                        Receipt {
                            stage: Some("observation_timeout".to_owned()),
                            ..Receipt::default()
                        }
                    }
                    None => continue,
                };
                if repository::settle(&self.pool, identity, receipt, Some(operation.row_version))
                    .await
                    .is_err()
                {
                    warn(&logs, "component_observation_unavailable");
                }
            }
        }
    }
}

pub(crate) async fn lock_admission(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('al1s-component-admission',0))")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn warn(logs: &mpsc::Sender<LocalLog>, message: &str) {
    let _ = logs.try_send(LocalLog {
        occurred_at: Utc::now(),
        level: Level::Warning,
        message: message.to_owned(),
    });
}
