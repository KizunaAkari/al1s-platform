use super::*;

impl TerminalMaintenance {
    pub(crate) async fn find(&self, terminal: Uuid, id: Uuid) -> Result<Option<Record>, ApiError> {
        Ok(sqlx::query_scalar::<_, Json<Record>>(
            "SELECT to_jsonb(c) FROM maa_maintenance_commands c WHERE terminal_id=$1 AND id=$2",
        )
        .bind(terminal)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .map(|row| row.0))
    }

    pub(super) async fn reserve(
        &self,
        terminal: Uuid,
        command: &Command,
        digest: &str,
        now: DateTime<Utc>,
        expires: DateTime<Utc>,
    ) -> Result<(Record, bool), ApiError> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query_scalar::<_, Json<Record>>(
            "INSERT INTO maa_maintenance_commands AS c (
                id,terminal_id,action,release_id,request_hash,state,submitted_at,expires_at,next_check_at,remote_version
             ) VALUES ($1,$2,$3,$4,$5,'pending',$6,$7,$8,0)
             ON CONFLICT DO NOTHING RETURNING to_jsonb(c)",
        )
        .bind(command.command_id).bind(terminal).bind(command.action.name()).bind(command.release_id)
        .bind(digest).bind(now).bind(expires).bind(now + TimeDelta::seconds(20))
        .fetch_optional(&mut *tx).await?;
        if let Some(Json(record)) = result {
            log_transition(&mut tx, &record, now).await?;
            tx.commit().await?;
            return Ok((record, true));
        }
        tx.rollback().await?;
        match self.find(terminal, command.command_id).await? {
            Some(previous) if previous.request_hash == digest => Ok((previous, false)),
            _ => Err(ApiError::Conflict(
                "maintenance_conflict",
                "Command identity conflict or another maintenance is active",
            )),
        }
    }

    pub(super) async fn due(&self) -> Result<Vec<(Uuid, Uuid)>, sqlx::Error> {
        sqlx::query_as(
            "WITH due AS (
                SELECT id FROM maa_maintenance_commands WHERE next_check_at<=now()
                AND (state IN ('pending','accepted','executing','recovering') OR
                    (state IN ('response_timeout','recovery_timeout') AND
                       submitted_at>now()-interval '7 days' AND late_state IS NULL))
                ORDER BY next_check_at,id LIMIT 4 FOR UPDATE SKIP LOCKED
             ) UPDATE maa_maintenance_commands c SET next_check_at=now() +
              CASE WHEN c.state IN ('pending','accepted','executing','recovering')
                   THEN interval '60 seconds' ELSE interval '1 hour' END
             FROM due WHERE c.id=due.id RETURNING c.terminal_id,c.id",
        )
        .fetch_all(&self.pool)
        .await
    }

    pub(super) async fn observe(
        &self,
        terminal: Uuid,
        id: Uuid,
        now: DateTime<Utc>,
        remote: Option<RemoteCommand>,
        refused: bool,
    ) -> Result<Record, ApiError> {
        let mut tx = self.pool.begin().await?;
        let Json(mut row) = sqlx::query_scalar::<_, Json<Record>>(
            "SELECT to_jsonb(c) FROM maa_maintenance_commands c WHERE terminal_id=$1 AND id=$2 FOR UPDATE",
        ).bind(terminal).bind(id).fetch_optional(&mut *tx).await?.ok_or(NOT_FOUND)?;
        let previous = row.state;
        let fields = (
            row.state,
            row.remote_version,
            row.started_at,
            row.late_state,
            row.late_observed_at,
            row.error_code.clone(),
        );
        apply(&mut row, now, remote, refused)?;
        if fields
            == (
                row.state,
                row.remote_version,
                row.started_at,
                row.late_state,
                row.late_observed_at,
                row.error_code.clone(),
            )
        {
            return Ok(row);
        }
        if previous != row.state && !row.state.active() {
            row.completed_at = Some(now);
        }
        sqlx::query(
            "UPDATE maa_maintenance_commands SET state=$2, remote_version=$3, started_at=$4,
               late_state=$5, late_observed_at=$6, error_code=$7, completed_at=$8 WHERE id=$1",
        )
        .bind(id)
        .bind(row.state.name())
        .bind(row.remote_version)
        .bind(row.started_at)
        .bind(row.late_state.map(State::name))
        .bind(row.late_observed_at)
        .bind(&row.error_code)
        .bind(row.completed_at)
        .execute(&mut *tx)
        .await?;
        if previous != row.state {
            log_transition(&mut tx, &row, now).await?;
        }
        tx.commit().await?;
        Ok(row)
    }
}

fn apply(
    row: &mut Record,
    now: DateTime<Utc>,
    remote: Option<RemoteCommand>,
    refused: bool,
) -> Result<(), ApiError> {
    if remote.as_ref().is_some_and(|receipt| {
        receipt.command_id != row.id
            || receipt.action != row.action
            || receipt.release_id != row.release_id
    }) {
        return Err(ApiError::Conflict(
            "maintenance_response_mismatch",
            "Command response is mismatched",
        ));
    }
    if !row.state.active() {
        if let Some(receipt) = remote {
            let late = receipt.late_state.or_else(|| {
                (!receipt.state.active() && receipt.state != row.state).then_some(receipt.state)
            });
            if late.is_some() {
                row.late_state = late;
                row.late_observed_at = Some(now);
            }
        }
        return Ok(());
    }
    let remote = remote.filter(|receipt| receipt.version > row.remote_version);
    if let Some(receipt) = &remote {
        row.remote_version = receipt.version;
        if row.started_at.is_none() {
            row.started_at = receipt.started_at.and_then(from_epoch).filter(|time| {
                *time >= row.submitted_at - TimeDelta::seconds(30)
                    && *time <= now + TimeDelta::seconds(30)
            });
        }
    }
    let duration = if row.action == Action::UpgradeContainer {
        1800
    } else {
        600
    };
    let deadline = row
        .started_at
        .map_or(row.expires_at, |time| time + TimeDelta::seconds(duration));
    if now >= deadline {
        row.state = if row.started_at.is_some() {
            State::RecoveryTimeout
        } else {
            State::ResponseTimeout
        };
        row.error_code = Some(row.state.name().to_owned());
        if let Some(receipt) = remote.filter(|receipt| !receipt.state.active()) {
            row.late_state = Some(receipt.state);
            row.late_observed_at = Some(now);
        }
    } else if refused {
        row.state = State::Refused;
        row.error_code = Some("host_management_rejected".to_owned());
    } else if let Some(receipt) = remote {
        if matches!(
            receipt.state,
            State::Executing | State::Recovering | State::Succeeded
        ) && row.started_at.is_none()
        {
            row.error_code = Some("invalid_execution_start_evidence".to_owned());
        } else {
            row.state = receipt.state;
            row.error_code = receipt.error_code;
        }
    }
    Ok(())
}

async fn log_transition(
    tx: &mut Transaction<'_, Postgres>,
    row: &Record,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let correlation = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
         VALUES (gen_random_uuid(),'system',$1,'terminal',$2,$3,$4,'Terminal maintenance state recorded','maa')",
    )
    .bind(format!("terminal.maintenance.{}",row.state.name())).bind(row.terminal_id).bind(correlation)
    .bind(json!({"command_id":row.id,"action":row.action,"state":row.state}))
    .execute(&mut **tx).await?;
    if row.state.failed() {
        sqlx::query(
            "INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,correlation_id,
                 occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
             VALUES (gen_random_uuid(),'terminal.maintenance_failed.v1',1,'terminal',$1,$2,$3,$4,'pending',0,$3,1,'maa')",
        ).bind(row.terminal_id).bind(correlation).bind(now)
         .bind(json!({"command_id":row.id,"reason":row.state})).execute(&mut **tx).await?;
    }
    Ok(())
}
