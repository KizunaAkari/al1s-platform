use super::*;
use crate::inventory::ComponentInventory;
use crate::terminal_maintenance::{
    Action, Command, Health, Record, RecoveryInput, RecoveryState, State as TerminalState, epoch,
};

pub(super) fn fingerprint(profile: &str, health: &Health) -> Option<String> {
    let fields = [
        &health.boot_id,
        &health.container_id,
        &health.container_started_at,
    ];
    if fields
        .iter()
        .any(|value| value.is_empty() || !value.is_ascii())
    {
        return None;
    }
    // Match json.dumps(..., sort_keys=True) for the ASCII host identity fields.
    let body = format!(
        "{{\"boot_id\": {}, \"container_id\": {}, \"container_started_at\": {}, \"profile\": {}}}",
        json!(health.boot_id),
        json!(health.container_id),
        json!(health.container_started_at),
        json!(profile),
    );
    Some(format!("{:x}", Sha256::digest(body.as_bytes())))
}

impl Operations {
    pub(super) async fn submit_terminal(
        &self,
        operation: &Operation,
        terminal: Uuid,
    ) -> Result<Receipt, ApiError> {
        let identity = operation.operation_id;
        if let Some(record) = self.terminals.find(terminal, identity).await? {
            return self.terminal_receipt(operation, terminal, record).await;
        }
        let health = self.terminals.health(terminal).await?;
        let inventory = ComponentInventory::new(self.pool.clone(), None);
        let source = inventory
            .linux_upgrade_entry(terminal)
            .await?
            .and_then(|entry| entry.source_identity)
            .and_then(|profile| fingerprint(&profile, &health));
        if source.as_deref() != Some(&operation.expected_source) {
            return Err(ApiError::Conflict(
                "component_source_changed",
                "Terminal instance changed after preflight",
            ));
        }
        self.terminals
            .submit(
                terminal,
                Command {
                    command_id: identity,
                    action: Action::UpgradeContainer,
                    release_id: Some(operation.release_id),
                    expires_at: epoch(operation.created_at + TimeDelta::minutes(10)),
                    confirm_interrupt: true,
                    expected_boot_id: health.boot_id,
                    expected_container_id: health.container_id,
                    expected_container_started_at: health.container_started_at,
                    confirmed_upgrade_id: health.unresolved_upgrade_id,
                },
            )
            .await?;
        Ok(Receipt {
            operation_id: Some(identity),
            state: State::Accepted,
            stage: Some("terminal_command_submitted".to_owned()),
            ..Receipt::default()
        })
    }

    pub(super) async fn observe_terminal(
        &self,
        operation: &Operation,
        terminal: Uuid,
    ) -> Result<Receipt, ApiError> {
        let record = self.terminals.get(terminal, operation.operation_id).await?;
        self.terminal_receipt(operation, terminal, record).await
    }

    async fn terminal_receipt(
        &self,
        operation: &Operation,
        terminal: Uuid,
        record: Record,
    ) -> Result<Receipt, ApiError> {
        let reported = if record.late_state == Some(TerminalState::Succeeded) {
            TerminalState::Succeeded
        } else {
            record.state
        };
        let state = match reported {
            TerminalState::Pending => State::Accepted,
            TerminalState::Accepted => State::Preparing,
            TerminalState::Executing => State::Switching,
            TerminalState::Recovering => State::Verifying,
            TerminalState::Succeeded => {
                let release = self.releases.get(operation.release_id).await?;
                let inventory = ComponentInventory::new(self.pool.clone(), None);
                let confirmed = inventory
                    .linux_profile(terminal)
                    .await?
                    .is_some_and(|profile| {
                        profile.service_status == "online"
                            && record
                                .completed_at
                                .zip(profile.last_seen_at)
                                .is_some_and(|(completed, last_seen)| last_seen >= completed)
                            && release
                                .input
                                .maa_version
                                .as_deref()
                                .filter(|value| !value.is_empty())
                                .is_none_or(|required| {
                                    profile.details["maa"]["version"].as_str() == Some(required)
                                        && profile.details["maa"]["execution_ready"].as_bool()
                                            == Some(true)
                                })
                    });
                if confirmed {
                    State::Succeeded
                } else {
                    State::Verifying
                }
            }
            TerminalState::Refused | TerminalState::Expired | TerminalState::Cancelled => {
                State::FailedSafe
            }
            _ => State::Unknown,
        };
        Ok(Receipt {
            operation_id: Some(operation.operation_id),
            state,
            stage: Some(record.state.name().to_owned()),
            proof: state.final_state(),
            error_code: record.error_code,
            recovery_point: None,
        })
    }

    pub(super) async fn reconcile_terminal(
        &self,
        current: &Operation,
        terminal: Uuid,
    ) -> Result<Receipt, ApiError> {
        let identity = current.operation_id;
        let key = identity.to_string();
        let health = self.terminals.health(terminal).await?;
        if health
            .unresolved_upgrade_id
            .as_deref()
            .is_some_and(|value| value != key)
        {
            return Err(ApiError::Conflict(
                "component_recovery_identity",
                "A different terminal upgrade is unresolved",
            ));
        }
        let exists = self.terminals.find(terminal, identity).await?.is_some();
        if !exists && Utc::now() - current.created_at > TimeDelta::seconds(615) {
            return Ok(recovery_receipt(identity, "command_not_submitted_expired"));
        }
        let outcome = self
            .terminals
            .recover(terminal, RecoveryInput { deployment_id: key })
            .await?;
        if outcome.resolved
            && matches!(
                outcome.status,
                Some(RecoveryState::Failed | RecoveryState::RolledBack)
            )
        {
            return Ok(recovery_receipt(identity, "terminal_deployment_reconciled"));
        }
        let record = self.terminals.poll_command(terminal, identity).await?;
        self.terminal_receipt(current, terminal, record).await
    }
}

fn recovery_receipt(identity: Uuid, stage: &str) -> Receipt {
    Receipt {
        operation_id: Some(identity),
        state: State::FailedSafe,
        proof: true,
        stage: Some(stage.to_owned()),
        ..Receipt::default()
    }
}
