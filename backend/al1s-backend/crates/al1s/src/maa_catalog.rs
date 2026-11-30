use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use crate::quick_tests::Error;

pub(crate) mod application_icon;
mod application_mutations;
mod applications;
mod documents;
mod editor_creation;
mod mutations;
#[cfg(test)]
#[path = "../../../../../automation-tests/rust/maa_catalog_postgres.rs"]
mod postgres_tests;
#[cfg(test)]
pub(crate) use postgres_tests::isolated_pool as isolated_catalog_pool;
mod reads;
mod strategies;
pub(crate) use documents::DocumentInput;
pub(crate) use mutations::normalize_name as normalize_script_name;
pub(crate) use mutations::{Mutation, Placement};
pub(crate) use reads::Scope;
pub(crate) use strategies::Definition as StrategyDefinition;
pub(crate) use strategies::create_in_transaction as create_import_strategy;

const SCRIPT_MISSING: Error = Error::maa(404, "script_not_found", "Script was not found");
const APPLICATION_MISSING: Error =
    Error::maa(404, "application_not_found", "Application was not found");
const VERSION_MISSING: Error = Error::maa(
    404,
    "script_version_not_found",
    "Script version was not found",
);
const STALE: Error = Error::maa(409, "stale_script", "Script changed concurrently");
const ORDER_CHANGED: Error = Error::maa(
    409,
    "script_order_changed",
    "脚本列表已变化, 请刷新后重试。",
);

const SCRIPT_FIELDS: &str = "s.id,s.application_id,s.name,s.script_type,s.status,
 s.current_version_id,s.candidate_version_id,s.row_version,s.created_at,s.updated_at";
const SAVED: &str =
    "s.deleted_at IS NULL AND s.status='active' AND s.current_version_id IS NOT NULL
 AND s.script_type IN ('module_start','module_process','module_end')";

#[derive(Clone)]
pub(crate) struct Store {
    pool: PgPool,
}

impl Store {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

pub(crate) struct Script {
    id: Uuid,
    application: Uuid,
    name: String,
    kind: String,
    status: String,
    current: Option<Uuid>,
    candidate: Option<Uuid>,
    pub row_version: i32,
    created: DateTime<Utc>,
    updated: DateTime<Utc>,
}

impl Script {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            application: row.try_get("application_id")?,
            name: row.try_get("name")?,
            kind: row.try_get("script_type")?,
            status: row.try_get("status")?,
            current: row.try_get("current_version_id")?,
            candidate: row.try_get("candidate_version_id")?,
            row_version: row.try_get("row_version")?,
            created: row.try_get("created_at")?,
            updated: row.try_get("updated_at")?,
        })
    }
    pub(crate) fn view(&self) -> Value {
        json!({"script_id":self.id,"application_id":self.application,"name":self.name,
            "script_type":self.kind,"status":self.status,"current_version_id":self.current,
            "candidate_version_id":self.candidate,"row_version":self.row_version,
            "created_at":timestamp(self.created,true),"updated_at":timestamp(self.updated,true)})
    }
    fn receipt_view(&self) -> Value {
        let mut result = self.view();
        result["created_at"] = json!(timestamp(self.created, false));
        result["updated_at"] = json!(timestamp(self.updated, false));
        result
    }
}

pub(crate) fn timestamp(value: DateTime<Utc>, use_z: bool) -> String {
    let precision = if value.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    value.to_rfc3339_opts(precision, use_z)
}

async fn script_row(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    lock: bool,
) -> Result<Script, Error> {
    let suffix = if lock { " FOR UPDATE" } else { "" };
    let query = format!(
        "SELECT {SCRIPT_FIELDS} FROM maa_scripts s WHERE s.id=$1 AND s.deleted_at IS NULL{suffix}"
    );
    let row = sqlx::query(&query)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(SCRIPT_MISSING)?;
    Ok(Script::from_row(&row)?)
}

async fn application(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    lock: bool,
) -> Result<String, Error> {
    let suffix = if lock { " FOR UPDATE" } else { "" };
    let query = format!(
        "SELECT package_name FROM maa_applications WHERE id=$1 AND deleted_at IS NULL{suffix}"
    );
    sqlx::query_scalar(&query)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(APPLICATION_MISSING)
}
