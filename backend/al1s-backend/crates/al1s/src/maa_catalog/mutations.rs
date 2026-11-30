use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use super::{
    Error, ORDER_CHANGED, SAVED, SCRIPT_FIELDS, STALE, Script, Store, application, reads,
    script_row,
};
use crate::unicode::{casefold, strip};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_script_names.rs"]
mod tests;

const SCRIPT_CONFLICT: Error = Error::maa(
    409,
    "script_conflict",
    "Script name conflicts with another active script",
);

pub(crate) struct Mutation {
    pub status: i32,
    pub body: Value,
    pub replayed: bool,
    pub created_at: DateTime<Utc>,
}

pub(super) enum Reservation {
    Replay(Mutation),
    Write(Write),
}

pub(super) struct Write {
    pub tx: Transaction<'static, Postgres>,
    operation: String,
    key: String,
    hash: String,
}

impl Reservation {
    pub(super) async fn acquire(
        pool: &PgPool,
        operation: String,
        key: &str,
        input: &Value,
    ) -> Result<Self, Error> {
        let key = strip(key);
        if !(1..=128).contains(&key.chars().count()) {
            return Err(Error::maa(
                422,
                "invalid_idempotency_key",
                "Idempotency key must contain 1 to 128 characters",
            ));
        }
        let hash = al1s_maa::manifest_hash(input);
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!("{operation}\u{1f}{key}"))
            .execute(&mut *tx)
            .await?;
        let existing = sqlx::query_as::<_, (String, i32, Value, DateTime<Utc>)>(
            "SELECT request_hash,response_status,response_body,created_at FROM maa_mutation_receipts
             WHERE operation=$1 AND idempotency_key=$2",
        )
        .bind(&operation)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((prior, status, body, created_at)) = existing {
            if hash != prior {
                return Err(Error::maa(
                    409,
                    "idempotency_key_conflict",
                    "Idempotency key was already used for a different request",
                ));
            }
            tx.commit().await?;
            return Ok(Self::Replay(Mutation {
                status,
                body,
                replayed: true,
                created_at,
            }));
        }
        Ok(Self::Write(Write {
            tx,
            operation,
            key: key.to_owned(),
            hash,
        }))
    }
}

impl Write {
    pub(super) async fn commit(
        mut self,
        kind: &str,
        id: Uuid,
        status: i32,
        body: Value,
    ) -> Result<Mutation, Error> {
        let now = Utc::now().trunc_subsecs(6);
        sqlx::query(
            "INSERT INTO maa_mutation_receipts (id,operation,idempotency_key,request_hash,aggregate_type,
                aggregate_id,response_status,response_body,created_at,expires_at)
             VALUES (gen_random_uuid(),$1,$2,$3,$4,$5,$6,$7,$8,$9)",
        ).bind(self.operation).bind(self.key).bind(self.hash).bind(kind).bind(id)
            .bind(status).bind(&body).bind(now).bind(now+TimeDelta::days(30))
            .execute(&mut *self.tx).await?;
        self.tx.commit().await?;
        Ok(Mutation {
            status,
            body,
            replayed: false,
            created_at: now,
        })
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Placement {
    Before,
    After,
}

impl Placement {
    fn name(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

impl Store {
    pub(crate) async fn rename(
        &self,
        id: Uuid,
        version: i64,
        name: &str,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        let normalized = normalize_name(name)?;
        let name = strip(name);
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.scripts.rename:{id}"),
            key,
            &json!({"name":name,"expected_row_version":version}),
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        let previous = script_row(&mut write.tx, id, true).await?;
        if i64::from(previous.row_version) != version {
            return Err(STALE);
        }
        let result = if previous.name == name {
            previous
        } else {
            let now = Utc::now();
            let query=format!(
                "UPDATE maa_scripts s SET name=$3,normalized_name=$4,updated_at=$5,row_version=row_version+1
                 WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL RETURNING {SCRIPT_FIELDS}",
            );
            let row = sqlx::query(&query)
                .bind(id)
                .bind(version)
                .bind(name)
                .bind(normalized)
                .bind(now)
                .fetch_optional(&mut *write.tx)
                .await
                .map_err(|error| {
                    if error
                        .as_database_error()
                        .is_some_and(|cause| cause.is_unique_violation())
                    {
                        SCRIPT_CONFLICT
                    } else {
                        error.into()
                    }
                })?
                .ok_or(STALE)?;
            let result = Script::from_row(&row)?;
            let details =
                json!({"previous_name":previous.name,"name":name,"row_version":result.row_version});
            let payload = json!({"script_id":id,"previous_name":previous.name,"name":name,"row_version":result.row_version});
            record(
                &mut write.tx,
                ("maa_script", id),
                (
                    "maa.script.rename",
                    "Maa script renamed",
                    "maa.script.renamed.v1",
                ),
                correlation,
                now,
                details,
                payload,
            )
            .await?;
            result
        };
        write
            .commit("maa_script", id, 200, result.receipt_view())
            .await
    }

    pub(crate) async fn delete_script(
        &self,
        id: Uuid,
        version: i64,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.scripts.delete:{id}"),
            key,
            &json!({"expected_row_version":version}),
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        let script = script_row(&mut write.tx, id, true).await?;
        if i64::from(script.row_version) != version {
            return Err(STALE);
        }
        if script.kind != "module_process" {
            return Err(Error::maa(
                409,
                "lifecycle_script_delete_forbidden",
                "只有过程脚本可单独删除; 开始和结束脚本须随分类一起处理。",
            ));
        }
        let mut references = reads::referrers(&mut write.tx, id, None, 51).await?;
        if !references.is_empty() {
            let more = references.len() > 50;
            references.truncate(50);
            return Err(Error::detailed(
                409,
                "script_in_use",
                "脚本仍被引用。请先修改并保存引用来源。",
                json!({"referrers":reads::referrer_view(references),"has_more":more}),
            ));
        }
        let used=sqlx::query_scalar::<_,bool>(
            "SELECT EXISTS(SELECT 1 FROM maa_strategy_modules m JOIN maa_strategies s ON s.current_version_id=m.strategy_version_id
              JOIN maa_script_versions v ON v.id=m.script_version_id WHERE s.deleted_at IS NULL AND v.script_id=$1)",
        ).bind(id).fetch_one(&mut *write.tx).await?;
        if used {
            return Err(Error::maa(
                409,
                "script_used_by_strategy",
                "脚本仍被当前组合策略引用。请先修改策略。",
            ));
        }
        let scheduled=sqlx::query_scalar::<_,bool>(
            "SELECT EXISTS(SELECT 1 FROM task_requests t JOIN task_schedules s ON s.task_request_id=t.id
                JOIN plan_occurrences p ON p.schedule_id=s.id
             WHERE t.deleted_at IS NULL AND t.lifecycle_status='active' AND t.source_module='maa'
               AND t.logical_content_id=$1 AND s.status IN ('active','paused') AND p.status='planned')",
        ).bind(format!("script:{id}")).fetch_one(&mut *write.tx).await?;
        if scheduled {
            return Err(Error::maa(
                409,
                "script_used_by_schedule",
                "脚本仍被活动计划引用。请先中止相关计划。",
            ));
        }
        let now = Utc::now();
        let changed = sqlx::query(
            "UPDATE maa_scripts SET deleted_at=$3,updated_at=$3,row_version=row_version+1
             WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL",
        )
        .bind(id)
        .bind(version)
        .bind(now)
        .execute(&mut *write.tx)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(STALE);
        }
        let details = json!({"script_id":id,"name":script.name});
        record(
            &mut write.tx,
            ("maa_script", id),
            (
                "maa.script.delete",
                "Maa script soft deleted; immutable versions retained",
                "maa.script.deleted.v1",
            ),
            correlation,
            now,
            details.clone(),
            details,
        )
        .await?;
        write
            .commit("maa_script", id, 200, json!({"deleted":true}))
            .await
    }

    pub(crate) async fn reorder(
        &self,
        app: Uuid,
        id: Uuid,
        target: Uuid,
        placement: Placement,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        if id == target {
            return Err(Error::maa(
                422,
                "invalid_script_order",
                "请选择其他脚本作为拖动目标。",
            ));
        }
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.scripts.reorder:{app}"),
            key,
            &json!({"script_id":id,"target_id":target,"placement":placement.name()}),
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        application(&mut write.tx, app, true).await?;
        let lock = format!(
            "SELECT s.id FROM maa_scripts s WHERE {SAVED} AND s.application_id=$1
            AND s.id IN ($2,$3) ORDER BY s.id FOR UPDATE"
        );
        if sqlx::query_scalar::<_, Uuid>(&lock)
            .bind(app)
            .bind(id)
            .bind(target)
            .fetch_all(&mut *write.tx)
            .await?
            .len()
            != 2
        {
            return Err(ORDER_CHANGED);
        }
        let (comparison, direction, endpoint) = match placement {
            Placement::Before => ("<", "DESC", "t.display_order-1"),
            Placement::After => (
                ">",
                "ASC",
                "greatest(nextval('maa_script_display_order_seq')::numeric,t.display_order+1)",
            ),
        };
        let query=format!(
            "WITH target AS (SELECT display_order,id FROM maa_scripts WHERE id=$3),
              neighbor AS (
                SELECT s.display_order FROM maa_scripts s CROSS JOIN target t
                WHERE {SAVED} AND s.application_id=$1 AND s.id<>$2
                    AND (s.display_order,s.id){comparison}(t.display_order,t.id)
                ORDER BY s.display_order {direction},s.id {direction} LIMIT 1
              )
             UPDATE maa_scripts s SET display_order=CASE WHEN n.display_order IS NULL THEN {endpoint}
                   ELSE (n.display_order+t.display_order)*0.5::numeric END
             FROM target t LEFT JOIN neighbor n ON true WHERE s.id=$2",
        );
        let changed = sqlx::query(&query)
            .bind(app)
            .bind(id)
            .bind(target)
            .execute(&mut *write.tx)
            .await?;
        if changed.rows_affected() != 1 {
            return Err(ORDER_CHANGED);
        }
        audit(
            &mut write.tx,
            ("maa_script", id),
            "maa.script.reorder",
            "Maa script display order changed",
            correlation,
            json!({"application_id":app,"target_id":target,"placement":placement.name()}),
        )
        .await?;
        write.commit("maa_application", app, 204, json!({})).await
    }
}

pub(crate) fn normalize_name(value: &str) -> Result<String, Error> {
    let normalized = value.nfkc().collect::<String>();
    let normalized = casefold(strip(&normalized));
    if !(1..=255).contains(&normalized.chars().count()) {
        return Err(Error::maa(
            400,
            "invalid_script_name",
            "Script name must contain 1 to 255 characters",
        ));
    }
    Ok(normalized)
}

async fn audit(
    tx: &mut Transaction<'_, Postgres>,
    target: (&str, Uuid),
    action: &str,
    summary: &str,
    correlation: Uuid,
    details: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_logs (id,actor_type,action,target_type,target_id,correlation_id,details,summary,owner_module)
         VALUES (gen_random_uuid(),'operator',$2,$6,$1,$3,$4,$5,'maa')",
    ).bind(target.1).bind(action).bind(correlation).bind(details).bind(summary).bind(target.0)
        .execute(&mut **tx).await?;
    Ok(())
}

pub(super) async fn record(
    tx: &mut Transaction<'_, Postgres>,
    target: (&str, Uuid),
    event: (&str, &str, &str),
    correlation: Uuid,
    now: DateTime<Utc>,
    details: Value,
    payload: Value,
) -> Result<(), sqlx::Error> {
    audit(tx, target, event.0, event.1, correlation, details).await?;
    sqlx::query(
        "INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,
            correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
         VALUES (gen_random_uuid(),$1,1,$6,$2,$3,$4,$5,'pending',0,$4,1,'maa')",
    ).bind(event.2).bind(target.1).bind(correlation).bind(now).bind(payload).bind(target.0)
        .execute(&mut **tx).await?;
    Ok(())
}
