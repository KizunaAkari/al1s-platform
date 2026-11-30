use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{
    ApiError as Error,
    enqueue::normalized_targets,
    queries::{Kind, ROUTE},
};

const ROUTE_CONFLICT: Error = Error::Conflict(
    "notification_route_conflict",
    "An equivalent route already exists",
);
const ROUTE_NOT_FOUND: Error = Error::Missing("notification_route_not_found", "Route not found");
pub(super) const CHANNEL_NOT_FOUND: Error =
    Error::Missing("notification_channel_not_found", "Channel not found");
pub(super) const REUSED_KEY: Error = Error::Conflict(
    "idempotency_key_conflict",
    "Idempotency key was already used with another request",
);
const TEMPLATE_INVALID: Error = Error::Invalid("invalid_template_key", "Template key is invalid");
const TARGETS_INVALID: Error = Error::Invalid("invalid_route_targets", "Route targets are invalid");

#[derive(Deserialize)]
pub(crate) struct CreateRoute {
    notification_kind: Kind,
    channel_id: Uuid,
    targets: Vec<String>,
    template_key: String,
}

impl CreateRoute {
    pub(crate) fn valid_shape(&self) -> bool {
        (1..=50).contains(&self.targets.len())
            && (1..=100).contains(&self.template_key.chars().count())
    }
}

pub(crate) async fn create_route(
    pool: &PgPool,
    id: Uuid,
    body: CreateRoute,
    correlation: Uuid,
) -> Result<Value, Error> {
    let kind = body.notification_kind;
    if matches!(kind, Kind::Forward) {
        return Err(Error::Conflict(
            "legacy_forward_retired",
            "Use Discord message rules for forwarding",
        ));
    }
    let targets = normalized_targets(&body.targets);
    if !(1..=50).contains(&targets.len()) {
        return Err(TARGETS_INVALID);
    }
    let targets = json!(targets);
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let channel = sqlx::query_scalar::<_, String>(
        "SELECT kind FROM notification_channels WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(body.channel_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(CHANNEL_NOT_FOUND)?;
    let allowed = match kind {
        Kind::ConditionalSkip => channel == "qq",
        Kind::ScriptFailure | Kind::StorageLow | Kind::OperationFailure => {
            matches!(channel.as_str(), "qq" | "smtp")
        }
        Kind::TerminalAlert | Kind::Test => true,
        Kind::Forward => false,
    };
    if !allowed {
        return Err(Error::InvalidDetail(
            "notification_route_channel_forbidden",
            format!("{channel} is not allowed for {}", kind.name()),
        ));
    }
    let sql=format!("INSERT INTO notification_routes AS r (id,notification_kind,channel_id,targets,template_key,
        enabled,row_version,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,true,1,$6,$6)
        ON CONFLICT DO NOTHING RETURNING {ROUTE}");
    let inserted = sqlx::query_scalar::<_, Value>(&sql)
        .bind(id)
        .bind(kind.name())
        .bind(body.channel_id)
        .bind(&targets)
        .bind(&body.template_key)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
    let route = if let Some(inserted) = inserted {
        event(
            &mut tx,
            "notification.route.created.v1",
            "notification_route",
            id,
            correlation,
            now,
            json!({"route_id":id,"notification_kind":kind.name(),"channel_id":body.channel_id}),
        )
        .await?;
        inserted
    } else {
        let sql = format!(
            "SELECT {ROUTE},r.deleted_at IS NOT NULL FROM notification_routes r WHERE r.id=$1"
        );
        let (existing, deleted) = sqlx::query_as::<_, (Value, bool)>(&sql)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(ROUTE_CONFLICT)?;
        if deleted
            || existing["notification_kind"] != kind.name()
            || existing["channel_id"] != json!(body.channel_id)
            || existing["targets"] != targets
            || existing["template_key"] != body.template_key
        {
            return Err(REUSED_KEY);
        }
        existing
    };
    tx.commit().await?;
    Ok(route)
}

#[derive(Deserialize)]
pub(crate) struct UpdateRoute {
    targets: Option<Vec<String>>,
    template_key: Option<String>,
    enabled: Option<bool>,
}

impl UpdateRoute {
    pub(crate) fn valid_shape(&self) -> bool {
        self.targets
            .as_ref()
            .is_none_or(|targets| (1..=50).contains(&targets.len()))
            && self
                .template_key
                .as_ref()
                .is_none_or(|value| (1..=100).contains(&value.chars().count()))
    }
}

pub(crate) async fn update_route(
    pool: &PgPool,
    id: Uuid,
    expected: i128,
    body: UpdateRoute,
    correlation: Uuid,
) -> Result<Value, Error> {
    if body.targets.is_none() && body.template_key.is_none() && body.enabled.is_none() {
        return Err(Error::Invalid(
            "no_notification_route_changes",
            "No route changes were supplied",
        ));
    }
    let targets = body
        .targets
        .as_ref()
        .map(|targets| normalized_targets(targets));
    if targets
        .as_ref()
        .is_some_and(|targets| !(1..=50).contains(&targets.len()))
    {
        return Err(TARGETS_INVALID);
    }
    let template = body.template_key.as_deref().map(crate::unicode::strip);
    if template.is_some_and(|value| !(1..=100).contains(&value.chars().count())) {
        return Err(TEMPLATE_INVALID);
    }
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let (version, kind, was_enabled) = sqlx::query_as::<_, (i32, String, bool)>(
        "SELECT row_version,notification_kind,enabled FROM notification_routes
        WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ROUTE_NOT_FOUND)?;
    require_version(version, expected)?;
    if kind == "forward" && body.enabled != Some(false) {
        return Err(Error::Conflict(
            "legacy_forward_retired",
            "Legacy forwarding route cannot be modified",
        ));
    }
    let enabled = body.enabled.unwrap_or(was_enabled);
    let sql=format!("UPDATE notification_routes r SET targets=COALESCE($3,r.targets),template_key=COALESCE($4,r.template_key),
        enabled=$5,row_version=r.row_version+1,updated_at=$6 WHERE r.id=$1 AND r.row_version=$2 RETURNING {ROUTE}");
    let route = sqlx::query_scalar::<_, Value>(&sql)
        .bind(id)
        .bind(version)
        .bind(targets.map(|people| json!(people)))
        .bind(template)
        .bind(enabled)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Conflict(
            "notification_route_version_conflict",
            "Route was modified by another request",
        ))?;
    let cancelled = if was_enabled && !enabled {
        cancel_pending(&mut tx, DeliveryScope::Route, id, now).await?
    } else {
        0
    };
    event(&mut tx,"notification.route.updated.v1","notification_route",id,correlation,now,
        json!({"route_id":id,"enabled":enabled,"cancelled_deliveries":cancelled,"row_version":route["row_version"]})).await?;
    tx.commit().await?;
    Ok(route)
}

pub(super) enum DeliveryScope {
    Channel,
    Route,
}

pub(super) async fn cancel_pending(
    tx: &mut Transaction<'_, Postgres>,
    scope: DeliveryScope,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let column = match scope {
        DeliveryScope::Channel => "channel_id",
        DeliveryScope::Route => "route_id",
    };
    let query=format!("UPDATE notification_deliveries SET status='cancelled',cancelled_at=$2,locked_by=NULL,locked_until=NULL,
        row_version=row_version+1 WHERE {column}=$1 AND status='pending'");
    Ok(sqlx::query(&query)
        .bind(id)
        .bind(now)
        .execute(&mut **tx)
        .await?
        .rows_affected())
}

pub(super) fn require_version(actual: i32, expected: i128) -> Result<(), Error> {
    if i128::from(actual) != expected {
        return Err(Error::ConflictDetail(
            "notification_version_conflict",
            format!("Expected row version {expected}, but current version is {actual}"),
        ));
    }
    Ok(())
}

pub(crate) async fn event(
    tx: &mut Transaction<'_, Postgres>,
    kind: &str,
    aggregate: &str,
    id: Uuid,
    correlation: Uuid,
    now: DateTime<Utc>,
    payload: Value,
) -> Result<(), sqlx::Error> {
    let action = kind.strip_suffix(".v1").unwrap_or(kind);
    sqlx::query("WITH published AS (INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,
         correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
         VALUES (gen_random_uuid(),$1,1,$2,$3,$4,$5,$6,'pending',0,$5,1,'information'))
        INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,owner_module)
        VALUES (gen_random_uuid(),'system',$7,$2,$3,$4,$6,'information')")
        .bind(kind).bind(aggregate).bind(id).bind(correlation).bind(now).bind(payload).bind(action).execute(&mut **tx).await?;
    Ok(())
}
