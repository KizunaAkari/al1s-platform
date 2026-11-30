use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Postgres, Transaction, types::Json};
use uuid::Uuid;

use super::Error;

#[derive(Serialize)]
pub(super) struct Change<'a> {
    pub aggregate_type: &'a str,
    pub aggregate_id: Uuid,
    pub from_status: Option<&'a str>,
    pub to_status: &'a str,
    pub reason_code: &'a str,
}

pub(super) async fn transitions(
    tx: &mut Transaction<'_, Postgres>,
    changes: &[Change<'_>],
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if changes.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO state_transitions (id,aggregate_type,aggregate_id,from_status,to_status,
            actor_type,reason_code,correlation_id,occurred_at)
         SELECT gen_random_uuid(),c.aggregate_type,c.aggregate_id,c.from_status,c.to_status,
           CASE WHEN left(c.reason_code,10)='execution_' THEN 'system' ELSE 'operator' END,
           c.reason_code,$2,$3
         FROM jsonb_to_recordset($1) c(aggregate_type text,aggregate_id uuid,from_status text,to_status text,reason_code text)",
    ).bind(Json(changes)).bind(correlation).bind(now).execute(&mut **tx).await?;
    Ok(())
}

pub(super) async fn record(
    tx: &mut Transaction<'_, Postgres>,
    event: (&str, &str, &str),
    aggregate: (&str, Uuid),
    correlation: Uuid,
    now: DateTime<Utc>,
    payload: Value,
) -> Result<(), sqlx::Error> {
    record_as(tx, event, aggregate, correlation, now, payload, "operator").await
}

pub(super) async fn record_as(
    tx: &mut Transaction<'_, Postgres>,
    event: (&str, &str, &str),
    aggregate: (&str, Uuid),
    correlation: Uuid,
    now: DateTime<Utc>,
    payload: Value,
    actor: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH written AS (
            INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,correlation_id,
                occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
            VALUES (gen_random_uuid(),$1,1,$2,$3,$4,$5,$6,'pending',0,$5,1,'maa')
         )
         INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,
             details,summary,owner_module)
         VALUES (gen_random_uuid(),$9,$7,$2,$3,$4,
             jsonb_build_object('reason_code',$8::text) || $6::jsonb,$8,'maa')",
    ).bind(event.0).bind(aggregate.0).bind(aggregate.1).bind(correlation).bind(now).bind(payload)
        .bind(event.1).bind(event.2).bind(actor).execute(&mut **tx).await?;
    Ok(())
}

pub(crate) async fn admit(
    tx: &mut Transaction<'_, Postgres>,
    terminal: Option<Uuid>,
    device: Option<Uuid>,
) -> Result<(), Error> {
    crate::component_operations::lock_admission(tx).await?;
    let manager = if let Some(device) = device {
        let manager = sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT managing_terminal_id FROM target_devices WHERE id=$1 FOR UPDATE",
        )
        .bind(device)
        .fetch_optional(&mut **tx)
        .await?
        .flatten();
        let moving=sqlx::query_scalar::<_,bool>(
            "SELECT EXISTS(SELECT 1 FROM device_authorities WHERE device_id=$1 AND state<>'active')",
        ).bind(device).fetch_one(&mut **tx).await?;
        if moving {
            return Err(Error::Conflict(
                "device_handoff_in_progress",
                "Device input authority is changing",
            ));
        }
        manager
    } else {
        None
    };
    let scope = terminal.or(manager).map(|id| format!("terminal:{id}"));
    let blocked=sqlx::query_scalar::<_,bool>(
        "SELECT EXISTS(SELECT 1 FROM component_operations
          WHERE scope IN ('platform',$1) AND state IN ('accepted','preparing','switching','verifying','unknown'))",
    ).bind(scope).fetch_one(&mut **tx).await?;
    if blocked {
        return Err(Error::Conflict(
            "component_under_maintenance",
            "Component upgrade blocks new work",
        ));
    }
    Ok(())
}
