use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use super::{
    APPLICATION_MISSING, Error, Mutation, Store, application,
    applications::{FIELDS, application_view},
    mutations::{Reservation, record},
};
use crate::unicode::strip;

impl Store {
    pub(crate) async fn rename_application(
        &self,
        app: Uuid,
        expected: i64,
        display_name: &str,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        let name = strip(display_name);
        if !(1..=255).contains(&name.chars().count()) {
            return Err(Error::maa(
                422,
                "invalid_application_name",
                "Application display name must contain 1 to 255 characters",
            ));
        }
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.applications.rename:{app}"),
            key,
            &json!({"display_name":name,"expected_row_version":expected}),
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        let previous = lock_application(&mut write.tx, app, expected).await?;
        let previous_name = previous.try_get::<String, _>("display_name")?;
        let result = if name == previous_name {
            previous
        } else {
            let now = Utc::now();
            let query = format!("UPDATE maa_applications a SET display_name=$3,updated_at=$4,row_version=row_version+1
                WHERE a.id=$1 AND a.row_version=$2 AND a.deleted_at IS NULL RETURNING {FIELDS}");
            let row = sqlx::query(&query)
                .bind(app)
                .bind(expected)
                .bind(name)
                .bind(now)
                .fetch_optional(&mut *write.tx)
                .await?
                .ok_or_else(|| stale(expected))?;
            record_change(&mut write.tx, app, ("maa.application.rename", "maa.application.renamed.v1"), correlation, now,
                json!({"previous_display_name":previous_name,"display_name":name,"row_version":row.try_get::<i32,_>("row_version")?})).await?;
            row
        };
        write
            .commit(
                "maa_application",
                app,
                200,
                application_view(&result, true)?,
            )
            .await
    }

    pub(crate) async fn set_application_icon(
        &self,
        app: Uuid,
        expected: i64,
        icon: Option<Vec<u8>>,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        let uploading = icon.is_some();
        let hash = icon
            .as_deref()
            .map(|bytes| format!("{:x}", Sha256::digest(bytes)));
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.applications.icon:{app}"),
            key,
            &json!({"icon_sha256":hash,"expected_row_version":expected}),
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        let previous = lock_application(&mut write.tx, app, expected).await?;
        let has_icon = previous
            .try_get::<Option<Vec<u8>>, _>("icon_png")?
            .is_some();
        if uploading && has_icon {
            return Err(Error::maa(
                409,
                "application_icon_exists",
                "请先删除现有图标",
            ));
        }
        let result = if !uploading && !has_icon {
            previous
        } else {
            let now = Utc::now();
            let query = format!(
                "UPDATE maa_applications a SET icon_png=$3,updated_at=$4,row_version=row_version+1
                WHERE a.id=$1 AND a.row_version=$2 AND a.deleted_at IS NULL RETURNING {FIELDS}"
            );
            let row = sqlx::query(&query)
                .bind(app)
                .bind(expected)
                .bind(icon)
                .bind(now)
                .fetch_optional(&mut *write.tx)
                .await?
                .ok_or_else(|| stale(expected))?;
            let action = if uploading {
                "maa.application.icon.upload"
            } else {
                "maa.application.icon.delete"
            };
            record_change(
                &mut write.tx,
                app,
                (action, "maa.application.icon.changed.v1"),
                correlation,
                now,
                json!({"row_version":row.try_get::<i32,_>("row_version")?,"has_icon":uploading}),
            )
            .await?;
            row
        };
        write
            .commit(
                "maa_application",
                app,
                200,
                application_view(&result, true)?,
            )
            .await
    }

    pub(crate) async fn application_delete_preview(&self, app: Uuid) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        application(&mut tx, app, false).await?;
        let (scripts, strategies, devices) = counts(&mut tx, app).await?;
        let mut blockers = active_tasks(&mut tx, app).await?;
        tx.commit().await?;
        let more = blockers.len() > 50;
        blockers.truncate(50);
        Ok(
            json!({"script_count":scripts,"strategy_count":strategies,"device_count":devices,
            "blocking_task_ids":blockers,"has_more_blockers":more}),
        )
    }

    pub(crate) async fn delete_application(
        &self,
        app: Uuid,
        expected: i64,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.applications.delete:{app}"),
            key,
            &json!({"expected_row_version":expected}),
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        lock_application(&mut write.tx, app, expected).await?;
        for table in ["maa_scripts", "maa_strategies"] {
            let query = format!(
                "SELECT count(*) FROM (SELECT id FROM {table}
                WHERE application_id=$1 AND deleted_at IS NULL ORDER BY id FOR UPDATE) locked"
            );
            sqlx::query_scalar::<_, i64>(&query)
                .bind(app)
                .fetch_one(&mut *write.tx)
                .await?;
        }
        let mut blockers = active_tasks(&mut write.tx, app).await?;
        if !blockers.is_empty() {
            let more = blockers.len() > 50;
            blockers.truncate(50);
            return Err(Error::detailed(
                409,
                "application_used_by_tasks",
                "分类被活动任务引用, 请先停止并清理这些任务。",
                json!({"task_ids":blockers,"has_more":more}),
            ));
        }
        let referenced = sqlx::query_scalar::<_,bool>(
            "WITH classification_references AS MATERIALIZED (
                SELECT r.source_version_id FROM maa_script_references r JOIN maa_scripts target ON target.id=r.target_script_id
                WHERE target.application_id=$1 AND target.deleted_at IS NULL)
             SELECT EXISTS(SELECT 1 FROM classification_references r JOIN maa_script_versions v ON v.id=r.source_version_id
                JOIN maa_scripts source ON source.id=v.script_id
                WHERE source.application_id<>$1 AND source.deleted_at IS NULL
                  AND (r.source_version_id IN (source.current_version_id,source.candidate_version_id) OR EXISTS(
                    SELECT 1 FROM maa_strategy_modules m JOIN maa_strategies st ON st.current_version_id=m.strategy_version_id
                    WHERE st.deleted_at IS NULL AND m.script_version_id=r.source_version_id)))",
        ).bind(app).fetch_one(&mut *write.tx).await?;
        if referenced {
            return Err(Error::maa(
                409,
                "application_external_reference",
                "分类脚本被其他分类引用, 无法删除",
            ));
        }
        let now = Utc::now();
        let strategies = sqlx::query("UPDATE maa_strategies SET deleted_at=$2,updated_at=$2,row_version=row_version+1,status='retired'
            WHERE application_id=$1 AND deleted_at IS NULL").bind(app).bind(now).execute(&mut *write.tx).await?.rows_affected();
        let scripts = sqlx::query(
            "UPDATE maa_scripts SET deleted_at=$2,updated_at=$2,row_version=row_version+1
            WHERE application_id=$1 AND deleted_at IS NULL",
        )
        .bind(app)
        .bind(now)
        .execute(&mut *write.tx)
        .await?
        .rows_affected();
        sqlx::query("UPDATE maa_application_devices SET deleted_at=$2 WHERE application_id=$1 AND deleted_at IS NULL")
            .bind(app).bind(now).execute(&mut *write.tx).await?;
        let changed = sqlx::query(
            "UPDATE maa_applications SET deleted_at=$3,updated_at=$3,row_version=row_version+1
            WHERE id=$1 AND row_version=$2 AND deleted_at IS NULL",
        )
        .bind(app)
        .bind(expected)
        .bind(now)
        .execute(&mut *write.tx)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(stale(expected));
        }
        record_change(
            &mut write.tx,
            app,
            ("maa.application.delete", "maa.application.retired.v1"),
            correlation,
            now,
            json!({"row_version":expected+1,"script_count":scripts,"strategy_count":strategies}),
        )
        .await?;
        write.commit("maa_application", app, 204, json!({})).await
    }
}

async fn lock_application(
    tx: &mut Transaction<'_, Postgres>,
    app: Uuid,
    expected: i64,
) -> Result<PgRow, Error> {
    let query = format!(
        "SELECT {FIELDS} FROM maa_applications a WHERE a.id=$1 AND a.deleted_at IS NULL FOR UPDATE"
    );
    let row = sqlx::query(&query)
        .bind(app)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(APPLICATION_MISSING)?;
    if i64::from(row.try_get::<i32, _>("row_version")?) != expected {
        return Err(stale(expected));
    }
    Ok(row)
}

fn stale(expected: i64) -> Error {
    Error::detailed(
        409,
        "stale_application",
        "Application changed concurrently",
        json!({"expected_row_version":expected}),
    )
}

async fn counts(tx: &mut Transaction<'_, Postgres>, app: Uuid) -> Result<(i64, i64, i64), Error> {
    Ok(sqlx::query_as("SELECT
        (SELECT count(*) FROM maa_scripts WHERE application_id=$1 AND deleted_at IS NULL),
        (SELECT count(*) FROM maa_strategies WHERE application_id=$1 AND deleted_at IS NULL),
        (SELECT count(*) FROM maa_application_devices WHERE application_id=$1 AND deleted_at IS NULL)")
        .bind(app).fetch_one(&mut **tx).await?)
}

async fn active_tasks(tx: &mut Transaction<'_, Postgres>, app: Uuid) -> Result<Vec<Uuid>, Error> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM (
       SELECT t.id FROM task_requests t JOIN maa_scripts s ON s.id=CASE
         WHEN t.logical_content_id ~ '^script:[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$'
         THEN substr(t.logical_content_id,8)::uuid END
       WHERE s.application_id=$1 AND s.deleted_at IS NULL AND t.source_module='maa'
         AND t.lifecycle_status='active' AND t.deleted_at IS NULL
       UNION ALL
       SELECT t.id FROM task_requests t JOIN maa_strategies s ON s.id=CASE
         WHEN t.logical_content_id ~ '^strategy:[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$'
         THEN substr(t.logical_content_id,10)::uuid END
       WHERE s.application_id=$1 AND s.deleted_at IS NULL AND t.source_module='maa'
         AND t.lifecycle_status='active' AND t.deleted_at IS NULL) tasks ORDER BY id LIMIT 51",
    )
    .bind(app)
    .fetch_all(&mut **tx)
    .await?)
}

async fn record_change(
    tx: &mut Transaction<'_, Postgres>,
    app: Uuid,
    event: (&str, &str),
    correlation: Uuid,
    now: DateTime<Utc>,
    details: Value,
) -> Result<(), sqlx::Error> {
    let mut payload = details.clone();
    payload["application_id"] = json!(app);
    record(
        tx,
        ("maa_application", app),
        (event.0, "Maa application metadata changed", event.1),
        correlation,
        now,
        details,
        payload,
    )
    .await
}
