use std::collections::HashMap;

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use super::{
    APPLICATION_MISSING, Error, Mutation, SAVED, Store, application, mutations::Reservation,
    timestamp,
};

pub(super) const FIELDS: &str =
    "a.id,a.package_name,a.display_name,a.row_version,a.created_at,a.updated_at,a.icon_png";
const PHONE_MISSING: Error = Error::maa(404, "target_device_not_found", "Phone is not registered");
const BINDING_MISSING: Error = Error::maa(
    404,
    "application_binding_not_found",
    "Phone is not bound here",
);

impl Store {
    pub(crate) async fn applications(
        &self,
        after: Option<Uuid>,
        limit: u8,
    ) -> Result<Value, Error> {
        let query = format!(
            "SELECT {FIELDS} FROM maa_applications a
            WHERE a.deleted_at IS NULL AND ($1::uuid IS NULL OR a.id>$1) ORDER BY a.id LIMIT $2"
        );
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(&query)
            .bind(after)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
        let ids = rows
            .iter()
            .map(|row| row.try_get::<Uuid, _>("id"))
            .collect::<Result<Vec<_>, _>>()?;
        let mut items = Vec::with_capacity(rows.len());
        if !ids.is_empty() {
            let query = format!(
                "SELECT s.application_id,count(*) FROM maa_scripts s
                WHERE {SAVED} AND s.application_id=ANY($1) GROUP BY s.application_id"
            );
            let counts = sqlx::query_as::<_, (Uuid, i64)>(&query)
                .bind(&ids)
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect::<HashMap<_, _>>();
            for (id, row) in ids.iter().zip(rows) {
                let mut entry = application_view(&row, false)?;
                entry["script_count"] = json!(counts.get(id).copied().unwrap_or_default());
                items.push(entry);
            }
        }
        tx.commit().await?;
        let next = ids.last().filter(|_| ids.len() == usize::from(limit));
        Ok(json!({"items":items,"next_after_id":next}))
    }

    pub(crate) async fn application_details(&self, id: Uuid) -> Result<Value, Error> {
        let query = format!(
            "SELECT {FIELDS} FROM maa_applications a WHERE a.id=$1 AND a.deleted_at IS NULL"
        );
        let row = sqlx::query(&query)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(APPLICATION_MISSING)?;
        Ok(application_view(&row, false)?)
    }

    pub(crate) async fn application_actions(&self, id: Uuid) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        application(&mut tx, id, false).await?;
        tx.commit().await?;
        Ok(json!({"rename":null,"delete":null}))
    }

    pub(crate) async fn application_devices(&self, app: Uuid) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        application(&mut tx, app, false).await?;
        let bindings = sqlx::query_as::<_, (Uuid, DateTime<Utc>)>(
            "SELECT device_id,created_at FROM maa_application_devices
            WHERE application_id=$1 AND deleted_at IS NULL ORDER BY device_id",
        )
        .bind(app)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Value::Array(bindings.into_iter().map(|(device, created)|
            json!({"application_id":app,"device_id":device,"created_at":timestamp(created,true)})).collect()))
    }

    pub(crate) async fn device_applications(&self, device: Uuid) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        lock_device(&mut tx, device).await?;
        let bindings = sqlx::query_as::<_, (Uuid, Option<String>, Option<String>)>(
            "WITH bindings AS (SELECT application_id FROM maa_application_devices
                 WHERE device_id=$1 AND deleted_at IS NULL ORDER BY application_id LIMIT 201)
             SELECT b.application_id,a.package_name,a.display_name FROM bindings b
                 LEFT JOIN maa_applications a ON a.id=b.application_id AND a.deleted_at IS NULL
             ORDER BY b.application_id",
        )
        .bind(device)
        .fetch_all(&mut *tx)
        .await?;
        if bindings.len() > 200 {
            return Err(Error::maa(
                409,
                "too_many_applications",
                "Too many phone categories",
            ));
        }
        tx.commit().await?;
        Ok(Value::Array(
            bindings
                .into_iter()
                .filter_map(|(id, package, name)| {
                    Some(json!({"application_id":id,"package_name":package?,"display_name":name?}))
                })
                .collect(),
        ))
    }

    pub(crate) async fn change_binding(
        &self,
        app: Uuid,
        device: Uuid,
        add: bool,
        key: &str,
    ) -> Result<Mutation, Error> {
        let action = if add { "bind" } else { "unbind" };
        let identity = json!({"application_id":app,"device_id":device});
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.applications.{action}:{app}:{device}"),
            key,
            &identity,
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        lock_device(&mut write.tx, device).await?;
        let package = application(&mut write.tx, app, true).await?;
        let existing = sqlx::query_scalar::<_, Uuid>(
            "SELECT application_id FROM maa_application_devices
            WHERE device_id=$1 AND package_name=$2 AND deleted_at IS NULL",
        )
        .bind(device)
        .bind(&package)
        .fetch_optional(&mut *write.tx)
        .await?;
        if add {
            match existing {
                Some(owner) if owner != app => {
                    return Err(Error::maa(
                        409,
                        "application_binding_conflict",
                        "Phone already uses another category for this application",
                    ));
                }
                None => {
                    sqlx::query("INSERT INTO maa_application_devices (id,application_id,device_id,package_name,created_at)
                        VALUES (gen_random_uuid(),$1,$2,$3,$4)")
                        .bind(app).bind(device).bind(&package).bind(Utc::now()).execute(&mut *write.tx).await
                        .map_err(|error| {
                            if error.as_database_error().is_some_and(|cause| cause.is_unique_violation()) {
                                Error::maa(409,"application_binding_conflict","Phone is already bound to this application")
                            } else { error.into() }
                        })?;
                }
                Some(_) => {}
            }
        } else {
            if existing != Some(app) {
                return Err(BINDING_MISSING);
            }
            let mut blockers = sqlx::query_scalar::<_, Uuid>(
                "SELECT DISTINCT t.id FROM task_requests t
                JOIN executions e ON e.task_request_id=t.id WHERE t.requested_target_device_id=$1
                AND t.source_module='maa' AND t.lifecycle_status='active' AND t.deleted_at IS NULL
                AND e.status IN ('waiting','queued','running') ORDER BY t.id LIMIT 51",
            )
            .bind(device)
            .fetch_all(&mut *write.tx)
            .await?;
            if !blockers.is_empty() {
                let more = blockers.len() > 50;
                blockers.truncate(50);
                return Err(Error::detailed(
                    409,
                    "application_binding_in_use",
                    "Phone has dispatched Maa work; stop it before unbinding",
                    json!({"task_ids":blockers,"has_more":more}),
                ));
            }
            let changed = sqlx::query(
                "UPDATE maa_application_devices SET deleted_at=$3
                WHERE application_id=$1 AND device_id=$2 AND deleted_at IS NULL",
            )
            .bind(app)
            .bind(device)
            .bind(Utc::now())
            .execute(&mut *write.tx)
            .await?;
            if changed.rows_affected() != 1 {
                return Err(BINDING_MISSING);
            }
        }
        write.commit("maa_application", app, 200, identity).await
    }
}

pub(super) fn application_view(row: &PgRow, receipt: bool) -> Result<Value, sqlx::Error> {
    let mut view = json!({"application_id":row.try_get::<Uuid,_>("id")?,"package_name":row.try_get::<String,_>("package_name")?,
        "display_name":row.try_get::<String,_>("display_name")?,"row_version":row.try_get::<i32,_>("row_version")?,
        "created_at":timestamp(row.try_get::<DateTime<Utc>,_>("created_at")?,!receipt),
        "updated_at":timestamp(row.try_get::<DateTime<Utc>,_>("updated_at")?,!receipt)});
    if !receipt {
        let icon = row
            .try_get::<Option<Vec<u8>>, _>("icon_png")?
            .map(|bytes| format!("data:image/png;base64,{}", STANDARD.encode(bytes)));
        view["icon_data_url"] = json!(icon);
    }
    Ok(view)
}

pub(super) async fn lock_device(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<(), Error> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM target_devices WHERE id=$1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(PHONE_MISSING)?;
    Ok(())
}
