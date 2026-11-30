mod notification;

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::mqtt::{Broker, Publisher};
use crate::retained_logs::{Level, LocalLog};

const OWNER: &str = "platform-mqtt-outbox";
const LEASE: Duration = Duration::from_secs(30);

struct Event {
    id: Uuid,
    kind: String,
    version: i32,
    aggregate_type: String,
    aggregate_id: Uuid,
    correlation: Uuid,
    occurred_at: DateTime<Utc>,
    payload: Value,
    row_version: i32,
}

impl Event {
    fn body(&self) -> String {
        json!({"event_id":self.id,"event_type":self.kind,"schema_version":self.version,
          "correlation_id":self.correlation,"occurred_at":crate::package::time(self.occurred_at.fixed_offset()),
          "payload":self.payload}).to_string()
    }

    fn hint(&self) -> Option<String> {
        if matches!(
            self.kind.as_str(),
            "task_package.available.v1" | "execution.cancel_requested.v1"
        ) {
            self.payload["terminal_id"]
                .as_str()
                .map(|id| format!("al1s/v1/terminals/{id}/hints"))
        } else {
            None
        }
    }
}

pub(crate) async fn run(
    pool: PgPool,
    broker: Broker,
    interval: Duration,
    mut ready: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
    logs: mpsc::Sender<LocalLog>,
) {
    let started = tokio::select! {
        _ = stop.changed() => false,
        result = ready.wait_for(|ready|*ready) => result.is_ok(),
    };
    if !started {
        if !*stop.borrow() {
            let _ = stop.changed().await;
        }
        return;
    }
    let mut publisher = Publisher::new(broker.clone());
    while !*stop.borrow() {
        let dispatched = dispatch(&pool, &mut publisher, &stop).await;
        let revoked = if *stop.borrow() {
            Ok(0)
        } else {
            revoke_expired(&pool, &broker, &stop).await
        };
        let message = match (dispatched, revoked) {
            (Ok(0), Ok(0)) => None,
            (Ok(_), Ok(_)) => Some((Level::Info, "platform_worker_cycle")),
            _ => Some((Level::Error, "platform_worker_retry")),
        };
        if let Some((level, event)) = message {
            let _ = logs.try_send(LocalLog {
                occurred_at: Utc::now(),
                level,
                message: event.to_owned(),
            });
        }
        tokio::select! {
            _ = stop.changed() => break,
            _ = publisher.idle(interval) => (),
        }
    }
}

async fn claim(pool: &PgPool, now: DateTime<Utc>) -> Result<Vec<Event>, sqlx::Error> {
    let rows = sqlx::query(
        "WITH candidate AS (
           SELECT id FROM outbox_events WHERE (status='pending' AND available_at<=$1)
             OR (status='processing' AND locked_until<=$1)
           ORDER BY available_at,created_at,id LIMIT 50 FOR UPDATE SKIP LOCKED
         ), claimed AS (
           UPDATE outbox_events e SET status='processing',locked_by=$2,locked_until=$1+INTERVAL '30 seconds',
               row_version=e.row_version+1 FROM candidate c WHERE e.id=c.id RETURNING e.*
         )
         SELECT id,event_type,schema_version,aggregate_type,aggregate_id,correlation_id,occurred_at,payload,row_version
         FROM claimed ORDER BY available_at,created_at,id",
    ).bind(now).bind(OWNER).fetch_all(pool).await?;
    rows.into_iter()
        .map(|row| {
            Ok(Event {
                id: row.try_get("id")?,
                kind: row.try_get("event_type")?,
                version: row.try_get("schema_version")?,
                aggregate_type: row.try_get("aggregate_type")?,
                aggregate_id: row.try_get("aggregate_id")?,
                correlation: row.try_get("correlation_id")?,
                occurred_at: row.try_get("occurred_at")?,
                payload: row.try_get("payload")?,
                row_version: row.try_get("row_version")?,
            })
        })
        .collect()
}

async fn dispatch(
    pool: &PgPool,
    publisher: &mut Publisher,
    stop: &watch::Receiver<bool>,
) -> Result<usize, sqlx::Error> {
    let deadline = Instant::now() + LEASE;
    let events = claim(pool, Utc::now()).await?;
    let mut delivered = Vec::new();
    let mut failed = Vec::new();
    for event in &events {
        if *stop.borrow() || Instant::now() >= deadline {
            break;
        }
        let mut shutdown = stop.clone();
        let send = async {
            notification::materialize(pool, event).await?;
            let hint = event.hint();
            publisher
                .send(
                    &format!("al1s/v1/events/{}", event.kind),
                    hint.as_deref(),
                    event.body(),
                )
                .await
        };
        let result = tokio::select! {
            _ = shutdown.changed() => None,
            result = timeout_at(deadline,send) => result.ok(),
        };
        match result {
            Some(Ok(())) => delivered.push((event.id, event.row_version)),
            Some(Err(error)) => failed.push((event.id, event.row_version, error)),
            None => {
                publisher.reset();
                break;
            }
        }
    }
    settle(pool, &delivered, &failed, Utc::now()).await?;
    Ok(events.len())
}

async fn settle(
    pool: &PgPool,
    delivered: &[(Uuid, i32)],
    failed: &[(Uuid, i32, &str)],
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if delivered.is_empty() && failed.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    if !delivered.is_empty() {
        let (ids, versions): (Vec<_>, Vec<_>) = delivered.iter().copied().unzip();
        sqlx::query(
            "UPDATE outbox_events e SET status='published',published_at=$3,locked_by=NULL,locked_until=NULL,
                last_error_type=NULL,row_version=e.row_version+1 FROM unnest($1::uuid[],$2::int[]) c(id,version)
             WHERE e.id=c.id AND e.row_version=c.version AND e.status='processing' AND e.locked_by=$4",
        ).bind(ids).bind(versions).bind(now).bind(OWNER).execute(&mut *tx).await?;
    }
    if !failed.is_empty() {
        let ids: Vec<_> = failed.iter().map(|row| row.0).collect();
        let versions: Vec<_> = failed.iter().map(|row| row.1).collect();
        let errors: Vec<_> = failed.iter().map(|row| row.2).collect();
        sqlx::query(
            "UPDATE outbox_events e SET status=CASE WHEN e.attempt_count>=7 THEN 'dead_letter' ELSE 'pending' END,
              attempt_count=e.attempt_count+1,available_at=$4+LEAST(900,5*(1<<LEAST(8,e.attempt_count)))*INTERVAL '1 second',
              locked_by=NULL,locked_until=NULL,last_error_type=c.error,row_version=e.row_version+1
             FROM unnest($1::uuid[],$2::int[],$3::text[]) c(id,version,error)
             WHERE e.id=c.id AND e.row_version=c.version AND e.status='processing' AND e.locked_by=$5",
        ).bind(ids).bind(versions).bind(errors).bind(now).bind(OWNER).execute(&mut *tx).await?;
    }
    tx.commit().await
}

async fn revoke_expired(
    pool: &PgPool,
    broker: &Broker,
    stop: &watch::Receiver<bool>,
) -> Result<u64, sqlx::Error> {
    let now = Utc::now();
    let deadline = Instant::now() + LEASE;
    let rows = sqlx::query_as::<_, (Uuid, i32, String, String)>(
        "SELECT id,row_version,username,role_name FROM terminal_mqtt_sessions
         WHERE status IN ('pending','active') AND expires_at<=$1 ORDER BY expires_at,id LIMIT 50",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    let mut count = 0;
    for (id, version, user, role) in rows {
        if *stop.borrow() || Instant::now() >= deadline {
            break;
        }
        let mut shutdown = stop.clone();
        let result = tokio::select! {
            _ = shutdown.changed() => None,
            result = timeout_at(deadline,broker.revoke(&user,&role)) => result.ok(),
        };
        if result != Some(Ok(())) {
            continue;
        }
        count += sqlx::query(
            "UPDATE terminal_mqtt_sessions SET status='expired',revoked_at=$3,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND status IN ('pending','active')",
        ).bind(id).bind(version).bind(now).execute(pool).await?.rows_affected();
    }
    Ok(count)
}
