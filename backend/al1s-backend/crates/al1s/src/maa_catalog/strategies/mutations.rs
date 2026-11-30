use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    Error, FIELDS, MISSING, Module, Store, Strategy, VERSION_FIELDS, Version, application, modules,
    strategy_row,
};
use crate::maa_catalog::{
    Mutation,
    documents::reference_change,
    mutations::{Reservation, normalize_name, record},
};
use crate::unicode::strip;

#[cfg(test)]
#[path = "../../../../../../../automation-tests/rust/maa_strategy_contract.rs"]
mod tests;

const STALE: Error = Error::maa(409, "stale_strategy", "Strategy changed concurrently");
const SCRIPT_MISSING: Error = Error::maa(
    422,
    "strategy_script_missing",
    "Every strategy module must reference an active script",
);
const SCRIPT_UNSAVED: Error = Error::maa(
    422,
    "strategy_script_unsaved",
    "Every strategy module must reference a saved script",
);
const MAX_WAIT: i32 = 14_400_000;

#[derive(Deserialize, Serialize)]
pub(crate) struct Definition {
    start_script_id: Uuid,
    process_modules: Vec<ProcessModule>,
    end_script_id: Uuid,
    #[serde(default)]
    start_wait_after_ms: i32,
    #[serde(default)]
    default_parameters: Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
struct ProcessModule {
    script_id: Uuid,
    #[serde(default)]
    wait_after_ms: i32,
}

impl Definition {
    fn validate(&self) -> Result<(), Error> {
        if self.process_modules.len() > 1000 {
            return Err(Error::maa(
                422,
                "too_many_strategy_modules",
                "A strategy can contain at most 1000 process modules",
            ));
        }
        let waits = std::iter::once(self.start_wait_after_ms).chain(
            self.process_modules
                .iter()
                .map(|module| module.wait_after_ms),
        );
        if waits
            .into_iter()
            .any(|wait| !(0..=MAX_WAIT).contains(&wait))
        {
            return Err(Error::maa(
                422,
                "invalid_strategy_wait",
                "Module wait must be an integer from 0 to 14400000 milliseconds",
            ));
        }
        Ok(())
    }
    fn requested(&self) -> Vec<(Uuid, &'static str, i32)> {
        std::iter::once((self.start_script_id, "start", self.start_wait_after_ms))
            .chain(
                self.process_modules
                    .iter()
                    .map(|module| (module.script_id, "process", module.wait_after_ms)),
            )
            .chain(std::iter::once((self.end_script_id, "end", 0)))
            .collect()
    }
}

impl Store {
    pub(crate) async fn create_strategy(
        &self,
        app: Uuid,
        name: &str,
        definition: Definition,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        definition.validate()?;
        let name = strip(name);
        let mut payload = json!(&definition);
        payload["application_id"] = json!(app);
        payload["name"] = json!(name);
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.strategies.create:{app}"),
            key,
            &payload,
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        let (id, result) = create_in_transaction(
            &mut write.tx,
            app,
            name,
            &definition,
            correlation,
            Utc::now(),
        )
        .await
        .map_err(|error| match error {
            Error::Database(error) => name_conflict(error),
            other => other,
        })?;
        write.commit("maa_strategy", id, 201, result).await
    }

    pub(crate) async fn save_strategy(
        &self,
        id: Uuid,
        expected: i64,
        definition: Definition,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        definition.validate()?;
        let mut payload = json!(&definition);
        payload["expected_row_version"] = json!(expected);
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.strategies.definition.save:{id}"),
            key,
            &payload,
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        // A category cascade locks its application before scripts and strategies.
        // Publication takes the same application lock before the version trigger reads scripts.
        sqlx::query_scalar::<_, Uuid>(
            "SELECT a.id FROM maa_applications a JOIN maa_strategies s ON s.application_id=a.id
            WHERE s.id=$1 AND s.deleted_at IS NULL FOR UPDATE OF a",
        )
        .bind(id)
        .fetch_optional(&mut *write.tx)
        .await?
        .ok_or(MISSING)?;
        let strategy = lock_version(&mut write.tx, id, expected).await?;
        let result = publish(
            &mut write.tx,
            &strategy,
            &definition,
            correlation,
            Utc::now(),
        )
        .await?;
        write.commit("maa_strategy", id, 200, result).await
    }

    pub(crate) async fn rename_strategy(
        &self,
        id: Uuid,
        expected: i64,
        name: &str,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        let normalized = normalize_strategy_name(name)?;
        let name = strip(name);
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.strategies.rename:{id}"),
            key,
            &json!({"name":name,"expected_row_version":expected}),
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        let strategy = lock_version(&mut write.tx, id, expected).await?;
        let saved = if strategy.name == name {
            strategy
        } else {
            let now = Utc::now();
            let query=format!("UPDATE maa_strategies s SET name=$3,normalized_name=$4,updated_at=$5,row_version=row_version+1
                WHERE s.id=$1 AND s.row_version=$2 AND s.status='active' AND s.deleted_at IS NULL RETURNING {FIELDS}");
            let row = sqlx::query(&query)
                .bind(id)
                .bind(expected)
                .bind(name)
                .bind(normalized)
                .bind(now)
                .fetch_optional(&mut *write.tx)
                .await
                .map_err(name_conflict)?
                .ok_or(STALE)?;
            let saved = Strategy::read(&row)?;
            event(&mut write.tx,id,("maa.strategy.rename","Maa strategy metadata changed","maa.strategy.renamed.v1"),
                correlation,now,json!({"previous_name":strategy.name,"name":saved.name,"row_version":saved.row_version})).await?;
            saved
        };
        write
            .commit("maa_strategy", id, 200, saved.view(false))
            .await
    }

    pub(crate) async fn delete_strategy(
        &self,
        id: Uuid,
        expected: i64,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.strategies.delete:{id}"),
            key,
            &json!({"expected_row_version":expected}),
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        lock_version(&mut write.tx, id, expected).await?;
        let schedules=sqlx::query_scalar::<_,i64>("SELECT count(*) FROM task_requests t JOIN task_schedules s ON s.task_request_id=t.id
            WHERE t.source_module='maa' AND t.logical_content_id=$1 AND t.deleted_at IS NULL AND t.lifecycle_status='active'
            AND s.status IN ('active','paused') AND EXISTS(SELECT 1 FROM plan_occurrences o WHERE o.schedule_id=s.id AND o.status='planned')")
            .bind(format!("strategy:{id}")).fetch_one(&mut *write.tx).await?;
        if schedules != 0 {
            return Err(Error::detailed(
                409,
                "strategy_has_active_schedules",
                "Strategy cannot be deleted while active schedules have future rounds",
                json!({"active_schedule_count":schedules}),
            ));
        }
        let now = Utc::now();
        let changed=sqlx::query("UPDATE maa_strategies SET status='retired',deleted_at=$3,updated_at=$3,row_version=row_version+1
            WHERE id=$1 AND row_version=$2 AND status='active' AND deleted_at IS NULL")
            .bind(id).bind(expected).bind(now).execute(&mut *write.tx).await?;
        if changed.rows_affected() != 1 {
            return Err(STALE);
        }
        event(
            &mut write.tx,
            id,
            (
                "maa.strategy.delete",
                "Maa strategy metadata changed",
                "maa.strategy.retired.v1",
            ),
            correlation,
            now,
            json!({"row_version":expected+1}),
        )
        .await?;
        write.commit("maa_strategy", id, 204, json!({})).await
    }
}

pub(crate) async fn create_in_transaction(
    tx: &mut Transaction<'_, Postgres>,
    app: Uuid,
    name: &str,
    definition: &Definition,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<(Uuid, Value), Error> {
    definition.validate()?;
    application(tx, app, true).await?;
    let normalized = normalize_strategy_name(name)?;
    let query=format!("INSERT INTO maa_strategies AS s (id,application_id,name,normalized_name,status,created_at,updated_at,row_version)
        VALUES (gen_random_uuid(),$1,$2,$3,'active',$4,$4,1) RETURNING {FIELDS}");
    let row = sqlx::query(&query)
        .bind(app)
        .bind(strip(name))
        .bind(normalized)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    let strategy = Strategy::read(&row)?;
    let result = publish(tx, &strategy, definition, correlation, now).await?;
    Ok((strategy.id, result))
}

async fn lock_version(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    expected: i64,
) -> Result<Strategy, Error> {
    let strategy = strategy_row(tx, id, true).await?;
    if i64::from(strategy.row_version) != expected {
        return Err(STALE);
    }
    Ok(strategy)
}

struct ScriptPin {
    application: Uuid,
    kind: String,
    status: String,
    current: Option<Uuid>,
}

fn pin_modules(
    app: Uuid,
    requested: &[(Uuid, &str, i32)],
    scripts: &HashMap<Uuid, ScriptPin>,
) -> Result<Vec<Module>, Error> {
    let ordered = requested
        .iter()
        .map(|(id, _, _)| scripts.get(id).ok_or(SCRIPT_MISSING))
        .collect::<Result<Vec<_>, _>>()?;
    if ordered.iter().any(|script| script.application != app) {
        return Err(Error::maa(
            422,
            "strategy_application_mismatch",
            "Every strategy module must belong to the strategy application",
        ));
    }
    if ordered
        .iter()
        .any(|script| script.status != "active" || script.current.is_none())
    {
        return Err(SCRIPT_UNSAVED);
    }
    ordered
        .into_iter()
        .zip(requested)
        .enumerate()
        .map(|(position, (script, (_, role, wait)))| {
            if script.kind.strip_prefix("module_") != Some(role) {
                return Err(Error::maa(
                    422,
                    "strategy_module_type_mismatch",
                    "Strategy order must be start, zero or more process modules, then end",
                ));
            }
            Ok(Module {
                position: position as i32,
                role: (*role).to_owned(),
                version: script.current.ok_or(SCRIPT_UNSAVED)?,
                wait: *wait,
            })
        })
        .collect()
}

fn strategy_manifest(app: Uuid, modules: &[Module], parameters: &Map<String, Value>) -> Value {
    let pinned = modules
        .iter()
        .map(|module| {
            json!({"position":module.position,"role":module.role,
        "script_version_id":module.version,"wait_after_ms":module.wait})
        })
        .collect::<Vec<_>>();
    json!({"schema_version":1,"application_id":app,"modules":pinned,"default_parameters":parameters})
}

async fn publish(
    tx: &mut Transaction<'_, Postgres>,
    strategy: &Strategy,
    definition: &Definition,
    correlation: Uuid,
    now: DateTime<Utc>,
) -> Result<Value, Error> {
    let requested = definition.requested();
    let ids = requested.iter().map(|(id, _, _)| *id).collect::<Vec<_>>();
    let rows = sqlx::query_as::<_, (Uuid, Uuid, String, String, Option<Uuid>)>(
        "SELECT id,application_id,script_type,status,current_version_id
        FROM maa_scripts WHERE id=ANY($1) AND deleted_at IS NULL",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    let scripts = rows
        .into_iter()
        .map(|(id, application, kind, status, current)| {
            (
                id,
                ScriptPin {
                    application,
                    kind,
                    status,
                    current,
                },
            )
        })
        .collect::<HashMap<_, _>>();
    let pinned = pin_modules(strategy.application, &requested, &scripts)?;
    let manifest = strategy_manifest(
        strategy.application,
        &pinned,
        &definition.default_parameters,
    );
    let hash = al1s_maa::manifest_hash(&manifest);
    let existing = format!(
        "SELECT {VERSION_FIELDS} FROM maa_strategy_versions WHERE strategy_id=$1 AND manifest_hash=$2"
    );
    let existing = sqlx::query(&existing)
        .bind(strategy.id)
        .bind(&hash)
        .fetch_optional(&mut **tx)
        .await?;
    let reused = existing.is_some();
    let (version, pinned) = if let Some(row) = existing {
        let version = Version::read(&row)?;
        let pinned = modules(tx, version.id).await?;
        (version, pinned)
    } else {
        let query=format!("INSERT INTO maa_strategy_versions (id,strategy_id,revision,schema_version,manifest_hash,manifest,created_at)
            SELECT gen_random_uuid(),$1,coalesce(max(revision),0)+1,1,$2,$3,$4 FROM maa_strategy_versions WHERE strategy_id=$1
            RETURNING {VERSION_FIELDS}");
        let row = sqlx::query(&query)
            .bind(strategy.id)
            .bind(&hash)
            .bind(&manifest)
            .bind(now)
            .fetch_one(&mut **tx)
            .await?;
        let version = Version::read(&row)?;
        sqlx::query("INSERT INTO maa_strategy_modules (strategy_version_id,position,module_role,script_version_id,wait_after_ms)
            SELECT $1,(m.ordinality-1)::int,m.value->>'role',(m.value->>'script_version_id')::uuid,(m.value->>'wait_after_ms')::int
            FROM jsonb_array_elements($2) WITH ORDINALITY m(value,ordinality)")
            .bind(version.id).bind(&manifest["modules"]).execute(&mut **tx).await?;
        (version, pinned)
    };
    let saved = if strategy.current == Some(version.id) {
        strategy.view(false)
    } else {
        let query=format!("UPDATE maa_strategies s SET current_version_id=$3,updated_at=$4,row_version=row_version+1
            WHERE s.id=$1 AND s.row_version=$2 AND s.status='active' AND s.deleted_at IS NULL RETURNING {FIELDS}");
        let row = sqlx::query(&query)
            .bind(strategy.id)
            .bind(strategy.row_version)
            .bind(version.id)
            .bind(now)
            .fetch_optional(&mut **tx)
            .await
            .map_err(reference_change)?
            .ok_or(STALE)?;
        let updated = Strategy::read(&row)?;
        event(tx,strategy.id,("maa.strategy.save","Maa strategy version saved","maa.strategy.version-saved.v1"),correlation,now,
            json!({"previous_version_id":strategy.current,"saved_version_id":version.id,"manifest_hash":version.hash,"row_version":updated.row_version})).await?;
        updated.view(false)
    };
    Ok(
        json!({"strategy":saved,"published_version":version.view(false),
        "modules":pinned.iter().map(Module::view).collect::<Vec<_>>(),"reused_version":reused}),
    )
}

async fn event(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    event: (&str, &str, &str),
    correlation: Uuid,
    now: DateTime<Utc>,
    details: Value,
) -> Result<(), sqlx::Error> {
    let mut payload = details.clone();
    payload["strategy_id"] = json!(id);
    record(
        tx,
        ("maa_strategy", id),
        event,
        correlation,
        now,
        details,
        payload,
    )
    .await
}

fn normalize_strategy_name(value: &str) -> Result<String, Error> {
    normalize_name(value).map_err(|_| {
        Error::maa(
            400,
            "invalid_strategy_name",
            "Strategy name must contain 1 to 255 characters",
        )
    })
}

fn name_conflict(error: sqlx::Error) -> Error {
    if error
        .as_database_error()
        .and_then(|error| error.constraint())
        == Some("uq_maa_strategies_active_name")
    {
        Error::maa(
            409,
            "strategy_name_conflict",
            "An active strategy with the same application and name already exists",
        )
    } else {
        error.into()
    }
}
