use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use super::{Error, Store, application, timestamp};

mod mutations;
pub(crate) use mutations::Definition;
pub(crate) use mutations::create_in_transaction;

const FIELDS: &str = "s.id,s.application_id,s.name,s.status,s.current_version_id,s.row_version,s.created_at,s.updated_at";
const VERSION_FIELDS: &str = "id,revision,schema_version,manifest_hash,created_at";
const MISSING: Error = Error::maa(404, "strategy_not_found", "Strategy was not found");
const VERSION_MISSING: Error = Error::maa(
    404,
    "strategy_version_not_found",
    "Strategy version was not found",
);
const PUBLISHED_MISSING: Error = Error::maa(
    409,
    "strategy_version_not_found",
    "Published version missing",
);

pub(crate) struct Strategy {
    id: Uuid,
    application: Uuid,
    name: String,
    status: String,
    current: Option<Uuid>,
    pub row_version: i32,
    created: DateTime<Utc>,
    updated: DateTime<Utc>,
}

impl Strategy {
    fn read(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            application: row.try_get("application_id")?,
            name: row.try_get("name")?,
            status: row.try_get("status")?,
            current: row.try_get("current_version_id")?,
            row_version: row.try_get("row_version")?,
            created: row.try_get("created_at")?,
            updated: row.try_get("updated_at")?,
        })
    }
    pub(crate) fn view(&self, utc_suffix: bool) -> Value {
        json!({"strategy_id":self.id,"application_id":self.application,"name":self.name,
            "status":self.status,"current_version_id":self.current,"row_version":self.row_version,
            "created_at":timestamp(self.created,utc_suffix),"updated_at":timestamp(self.updated,utc_suffix)})
    }
}

struct Version {
    id: Uuid,
    revision: i32,
    schema: i32,
    hash: String,
    created: DateTime<Utc>,
}

impl Version {
    fn read(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            revision: row.try_get("revision")?,
            schema: row.try_get("schema_version")?,
            hash: row.try_get("manifest_hash")?,
            created: row.try_get("created_at")?,
        })
    }
    fn view(&self, utc_suffix: bool) -> Value {
        json!({"strategy_version_id":self.id,"revision":self.revision,"schema_version":self.schema,
            "manifest_hash":self.hash,"created_at":timestamp(self.created,utc_suffix)})
    }
}

struct Module {
    position: i32,
    role: String,
    version: Uuid,
    wait: i32,
}

impl Module {
    fn view(&self) -> Value {
        json!({"position":self.position,"module_role":self.role,"script_version_id":self.version,"wait_after_ms":self.wait})
    }
}

impl Store {
    pub(crate) async fn strategies(
        &self,
        app: Option<Uuid>,
        after: Option<Uuid>,
        limit: u8,
    ) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        if let Some(app) = app {
            application(&mut tx, app, false).await?;
        }
        let query=format!("SELECT {FIELDS} FROM maa_strategies s WHERE s.deleted_at IS NULL
            AND ($1::uuid IS NULL OR s.application_id=$1) AND ($2::uuid IS NULL OR s.id>$2) ORDER BY s.id LIMIT $3");
        let rows = sqlx::query(&query)
            .bind(app)
            .bind(after)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let entries = rows
            .iter()
            .map(Strategy::read)
            .collect::<Result<Vec<_>, _>>()?;
        let next = entries
            .last()
            .filter(|_| entries.len() == usize::from(limit))
            .map(|entry| entry.id);
        Ok(
            json!({"items":entries.iter().map(|entry|entry.view(true)).collect::<Vec<_>>(),"next_after_id":next}),
        )
    }

    pub(crate) async fn strategy(&self, id: Uuid) -> Result<Strategy, Error> {
        let mut tx = self.pool.begin().await?;
        let strategy = strategy_row(&mut tx, id, false).await?;
        tx.commit().await?;
        Ok(strategy)
    }

    pub(crate) async fn strategy_edit_definition(&self, id: Uuid) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        let strategy = strategy_row(&mut tx, id, false).await?;
        let current = strategy.current.ok_or(PUBLISHED_MISSING)?;
        let defaults = sqlx::query_scalar::<_, Value>(
            "SELECT coalesce(manifest->'default_parameters','{}'::jsonb) FROM maa_strategy_versions
             WHERE id=$1 AND strategy_id=$2",
        )
        .bind(current)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PUBLISHED_MISSING)?;
        let rows = sqlx::query_as::<_, (String, i32, Option<Uuid>)>(
            "SELECT m.module_role,m.wait_after_ms,v.script_id
            FROM maa_strategy_modules m LEFT JOIN maa_script_versions v ON v.id=m.script_version_id
            WHERE m.strategy_version_id=$1 ORDER BY m.position LIMIT 1003",
        )
        .bind(current)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        if !(2..=1002).contains(&rows.len())
            || rows[0].0 != "start"
            || rows[rows.len() - 1].0 != "end"
            || rows[1..rows.len() - 1].iter().any(|row| row.0 != "process")
        {
            return Err(Error::maa(
                409,
                "invalid_strategy_modules",
                "Invalid module order",
            ));
        }
        let script_id = |value: Option<Uuid>| {
            value.ok_or(Error::maa(
                409,
                "script_version_not_found",
                "Referenced version missing",
            ))
        };
        let start = script_id(rows[0].2)?;
        let end = script_id(rows[rows.len() - 1].2)?;
        let process = rows[1..rows.len() - 1]
            .iter()
            .map(|(_, wait, owner)| {
                Ok(json!({"script_id":script_id(*owner)?,"wait_after_ms":wait}))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(json!({"strategy":strategy.view(true),"definition":{
            "start_script_id":start,"end_script_id":end,"start_wait_after_ms":rows[0].1,
            "process_modules":process,"default_parameters":defaults}}))
    }

    pub(crate) async fn strategy_versions(
        &self,
        id: Uuid,
        after: Option<i64>,
        limit: u8,
    ) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        strategy_row(&mut tx, id, false).await?;
        let query = format!(
            "SELECT {VERSION_FIELDS} FROM maa_strategy_versions WHERE strategy_id=$1
            AND ($2::bigint IS NULL OR revision>$2) ORDER BY revision LIMIT $3"
        );
        let rows = sqlx::query(&query)
            .bind(id)
            .bind(after)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let entries = rows
            .iter()
            .map(Version::read)
            .collect::<Result<Vec<_>, _>>()?;
        let next = entries
            .last()
            .filter(|_| entries.len() == usize::from(limit))
            .map(|entry| entry.revision);
        Ok(
            json!({"items":entries.iter().map(|entry|entry.view(true)).collect::<Vec<_>>(),"next_after_revision":next}),
        )
    }

    pub(crate) async fn strategy_version(&self, id: Uuid, version: Uuid) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        let (summary, manifest) = strategy_version(&mut tx, id, version)
            .await?
            .ok_or(VERSION_MISSING)?;
        let modules = modules(&mut tx, version).await?;
        tx.commit().await?;
        let mut result = summary.view(true);
        result["strategy_id"] = json!(id);
        result["manifest"] = manifest;
        result["modules"] = json!(modules.iter().map(Module::view).collect::<Vec<_>>());
        Ok(result)
    }
}

async fn strategy_row(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    lock: bool,
) -> Result<Strategy, Error> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    let query = format!(
        "SELECT {FIELDS} FROM maa_strategies s WHERE s.id=$1 AND s.deleted_at IS NULL{lock}"
    );
    let row = sqlx::query(&query)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(MISSING)?;
    Ok(Strategy::read(&row)?)
}

async fn strategy_version(
    tx: &mut Transaction<'_, Postgres>,
    strategy: Uuid,
    version: Uuid,
) -> Result<Option<(Version, Value)>, sqlx::Error> {
    let query = format!(
        "SELECT {VERSION_FIELDS},manifest FROM maa_strategy_versions WHERE id=$1 AND strategy_id=$2"
    );
    let row = sqlx::query(&query)
        .bind(version)
        .bind(strategy)
        .fetch_optional(&mut **tx)
        .await?;
    row.map(|row| Ok((Version::read(&row)?, row.try_get("manifest")?)))
        .transpose()
}

async fn modules(
    tx: &mut Transaction<'_, Postgres>,
    version: Uuid,
) -> Result<Vec<Module>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i32, String, Uuid, i32)>(
        "SELECT position,module_role,script_version_id,wait_after_ms
        FROM maa_strategy_modules WHERE strategy_version_id=$1 ORDER BY position",
    )
    .bind(version)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(position, role, version, wait)| Module {
            position,
            role,
            version,
            wait,
        })
        .collect())
}
