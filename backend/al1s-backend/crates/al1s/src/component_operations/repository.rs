use super::*;

const RECORD: &str = "jsonb_build_object(
    'operation_id',o.id,'component',o.component,
    'target',jsonb_build_object(
        'kind',CASE WHEN o.terminal_id IS NOT NULL THEN 'terminal'
                    WHEN o.scope LIKE 'bot:%' THEN 'bot' ELSE 'platform' END,
        'terminal_id',o.terminal_id,'bot_alias',CASE WHEN o.scope LIKE 'bot:%' THEN substr(o.scope,5) END),
    'release_id',o.release_id,'expected_source',o.expected_source,
    'state',o.state,'stage',o.stage,'created_at',o.created_at,'updated_at',o.updated_at,
    'row_version',o.row_version,'error_code',o.error_code,'recovery_point',o.recovery_point)";

pub(super) async fn get(pool: &PgPool, identity: Uuid) -> Result<Operation, ApiError> {
    sqlx::query_scalar::<_, Json<Operation>>(&format!(
        "SELECT {RECORD} FROM component_operations o WHERE id=$1"
    ))
    .bind(identity)
    .fetch_optional(pool)
    .await?
    .map(|row| row.0)
    .ok_or(MISSING)
}

pub(super) async fn find(
    db: &mut sqlx::PgConnection,
    scope: &str,
    key: &str,
    hash: &str,
) -> Result<Option<Operation>, ApiError> {
    let prior = sqlx::query_as::<_, (Json<Operation>, String)>(
        &format!("SELECT {RECORD},request_hash FROM component_operations o WHERE scope=$1 AND idempotency_key=$2"),
    ).bind(scope).bind(key).fetch_optional(db).await?;
    match prior {
        Some((Json(row), request_hash)) if request_hash == hash => Ok(Some(row)),
        Some(_) => Err(IDENTITY),
        None => Ok(None),
    }
}

pub(super) async fn blocked(
    db: &mut sqlx::PgConnection,
    target: Target,
) -> Result<bool, sqlx::Error> {
    let scope = target.scope();
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM component_operations
           WHERE ($1='platform' OR scope IN ('platform',$1))
             AND state NOT IN ('succeeded','failed_safe'))
         OR ($1 NOT LIKE 'bot:%' AND (
            EXISTS(SELECT 1 FROM executions WHERE ($2::uuid IS NULL OR terminal_id=$2)
                   AND status IN ('waiting','queued','running'))
            OR EXISTS(SELECT 1 FROM maa_quick_test_sessions WHERE ($2::uuid IS NULL OR terminal_id=$2)
                      AND status IN ('issued','claimed'))))",
    ).bind(scope).bind(target.terminal_id).fetch_one(db).await
}

pub(super) async fn reserve(
    pool: &PgPool,
    input: &Upgrade,
    scope: &str,
    request_hash: &str,
) -> Result<(Operation, bool), ApiError> {
    let mut tx = pool.begin().await?;
    lock_admission(&mut tx).await?;
    if let Some(prior) = find(&mut tx, scope, &input.idempotency_key, request_hash).await? {
        tx.commit().await?;
        return Ok((prior, false));
    }
    if blocked(&mut tx, input.target).await? {
        return Err(ACTIVE_WORK);
    }
    let inserted = sqlx::query_scalar::<_, Json<Operation>>(&format!(
        "INSERT INTO component_operations AS o (
            id,component,scope,terminal_id,release_id,expected_source,
            idempotency_key,request_hash,state,stage,created_at,updated_at,row_version)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'accepted','accepted',now(),now(),1)
         RETURNING {RECORD}",
    ))
    .bind(Uuid::new_v4())
    .bind(input.component.name())
    .bind(scope)
    .bind(input.target.terminal_id)
    .bind(input.release_id)
    .bind(&input.expected_source)
    .bind(&input.idempotency_key)
    .bind(request_hash)
    .fetch_one(&mut *tx)
    .await;
    let Json(operation) = match inserted {
        Ok(value) => value,
        Err(error)
            if error
                .as_database_error()
                .is_some_and(|error| error.is_unique_violation()) =>
        {
            return Err(ApiError::Conflict(
                "component_upgrade_conflict",
                "Another upgrade holds this scope",
            ));
        }
        Err(error) => return Err(error.into()),
    };
    tx.commit().await?;
    Ok((operation, true))
}

pub(super) async fn settle(
    pool: &PgPool,
    identity: Uuid,
    receipt: Receipt,
    expected: Option<i32>,
) -> Result<Operation, ApiError> {
    if receipt.operation_id.is_some_and(|id| id != identity) {
        return Err(ApiError::Conflict(
            "component_receipt_identity",
            "Upgrade receipt identity changed",
        ));
    }
    let mut tx = pool.begin().await?;
    let Json(current) = sqlx::query_scalar::<_, Json<Operation>>(&format!(
        "SELECT {RECORD} FROM component_operations o WHERE id=$1 FOR UPDATE",
    ))
    .bind(identity)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(MISSING)?;
    if current.state.final_state() || expected.is_some_and(|version| current.row_version != version)
    {
        return Ok(current);
    }
    receipt.validate_transition(current.state)?;
    let text = |value: &str, length| {
        value
            .chars()
            .filter(|&c| c != '\0')
            .take(length)
            .collect::<String>()
    };
    let stage = text(receipt.stage.as_deref().unwrap_or(receipt.state.name()), 64);
    let error = receipt.error_code.as_deref().map(|value| text(value, 64));
    let point = receipt
        .recovery_point
        .as_deref()
        .map(|value| text(value, 128));
    // Polling the same physical receipt must leave the concurrency token stable.
    if current.state == receipt.state
        && current.stage == stage
        && current.error_code == error
        && point
            .as_ref()
            .is_none_or(|value| current.recovery_point.as_ref() == Some(value))
    {
        return Ok(current);
    }
    let Json(updated) = sqlx::query_scalar::<_, Json<Operation>>(&format!(
        "UPDATE component_operations AS o
         SET state=$2,stage=$3,error_code=$4,recovery_point=coalesce($5,recovery_point),
             updated_at=now(),row_version=row_version+1 WHERE id=$1
         RETURNING {RECORD}",
    ))
    .bind(identity)
    .bind(receipt.state.name())
    .bind(stage)
    .bind(error)
    .bind(point)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(updated)
}

pub(super) async fn list(
    pool: &PgPool,
    limit: i64,
    cursor: Option<Uuid>,
    alias: Option<Alias>,
) -> Result<Value, ApiError> {
    let scope = alias.map(|alias| format!("bot:{}", alias.name()));
    let anchor = if let Some(identity) = cursor {
        Some(sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT created_at FROM component_operations WHERE id=$1 AND ($2::text IS NULL OR scope=$2)",
        ).bind(identity).bind(&scope).fetch_optional(pool).await?.ok_or(ApiError::Missing(
            "component_operation_cursor_not_found", "Component Operation Cursor not found",
        ))?)
    } else {
        None
    };
    let query = format!("SELECT {RECORD} FROM component_operations o
        WHERE ($1::text IS NULL OR scope=$1) AND ($2::timestamptz IS NULL OR (created_at,id)<($2,$3))
        ORDER BY created_at DESC,id DESC LIMIT $4");
    let mut rows = sqlx::query_scalar::<_, Json<Operation>>(&query)
        .bind(scope)
        .bind(anchor)
        .bind(cursor)
        .bind(limit + 1)
        .fetch_all(pool)
        .await?;
    let next_cursor = if rows.len() > limit as usize {
        rows.pop();
        rows.last().map(|row| row.0.operation_id)
    } else {
        None
    };
    let items: Vec<_> = rows.into_iter().map(|row| row.0).collect();
    Ok(json!({"items":items,"next_cursor":next_cursor}))
}

pub(super) async fn active(
    pool: &PgPool,
    include_host: bool,
) -> Result<Vec<Json<Operation>>, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "SELECT {RECORD} FROM component_operations o
         WHERE ($1 OR terminal_id IS NOT NULL) AND state NOT IN ('succeeded','failed_safe')
         ORDER BY updated_at,id LIMIT 25",
    ))
    .bind(include_host)
    .fetch_all(pool)
    .await
}
