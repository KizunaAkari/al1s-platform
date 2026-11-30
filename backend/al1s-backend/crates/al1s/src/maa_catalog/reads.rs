use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    Error, ORDER_CHANGED, SAVED, SCRIPT_FIELDS, SCRIPT_MISSING, Script, Store, VERSION_MISSING,
    application, script_row, timestamp,
};

pub(crate) enum Scope {
    Active(Option<Uuid>),
    Drafts(Uuid),
    Library(Uuid),
}

impl Store {
    pub(crate) async fn scripts(
        &self,
        scope: Scope,
        after: Option<Uuid>,
        limit: u8,
    ) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        let (constraint,binding,ordering)=match scope{
            Scope::Active(app) => {
                if let Some(app)=app{application(&mut tx,app,false).await?;}
                ("s.deleted_at IS NULL AND ($1::uuid IS NULL OR s.application_id=$1)
                    AND ($2::uuid IS NULL OR s.id>$2)",app,"s.id")
            }
            Scope::Drafts(device)=>(
                "s.deleted_at IS NULL AND s.current_version_id IS NULL AND s.candidate_version_id IS NULL
                 AND s.script_type IN ('module_start','module_process','module_end')
                 AND ($2::uuid IS NULL OR s.id>$2)
                 AND EXISTS(SELECT 1 FROM maa_application_devices d JOIN maa_applications a ON a.id=d.application_id
                     WHERE d.application_id=s.application_id AND d.device_id=$1 AND d.deleted_at IS NULL
                       AND a.deleted_at IS NULL)",
                Some(device),"s.id",
            ),
            Scope::Library(app)=>{
                application(&mut tx,app,false).await?;
                let query=format!("WITH anchor AS (SELECT s.display_order,s.id FROM maa_scripts s
                  WHERE {SAVED} AND s.application_id=$1 AND s.id=$2)
                  SELECT {SCRIPT_FIELDS} FROM maa_scripts s WHERE {SAVED} AND s.application_id=$1
                    AND ($2::uuid IS NULL OR (s.display_order,s.id) >(SELECT display_order,id FROM anchor))
                  ORDER BY s.display_order,s.id LIMIT $3");
                if let Some(after)=after {
                    let anchor=format!("SELECT EXISTS(SELECT 1 FROM maa_scripts s WHERE {SAVED} AND s.application_id=$1 AND s.id=$2)");
                    if !sqlx::query_scalar::<_,bool>(&anchor).bind(app).bind(after).fetch_one(&mut *tx).await?{
                        return Err(ORDER_CHANGED);
                    }
                }
                let entries=script_page(&mut tx,&query,Some(app),after,limit).await?;
                tx.commit().await?;
                return Ok(entries);
            }
        };
        let query = format!(
            "SELECT {SCRIPT_FIELDS} FROM maa_scripts s WHERE {constraint}
            ORDER BY {ordering} LIMIT $3"
        );
        let entries = script_page(&mut tx, &query, binding, after, limit).await?;
        tx.commit().await?;
        Ok(entries)
    }

    pub(crate) async fn script(&self, id: Uuid) -> Result<Script, Error> {
        let mut tx = self.pool.begin().await?;
        let script = script_row(&mut tx, id, false).await?;
        tx.commit().await?;
        Ok(script)
    }

    pub(crate) async fn versions(
        &self,
        script: Uuid,
        after: Option<i64>,
        limit: u8,
        newest: bool,
    ) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM maa_scripts WHERE id=$1 AND deleted_at IS NULL)",
        )
        .bind(script)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            return Err(SCRIPT_MISSING);
        }
        let (comparison, order) = if newest { ("<", "DESC") } else { (">", "ASC") };
        let query = format!(
            "SELECT id,revision,schema_version,manifest_hash,created_at FROM maa_script_versions
            WHERE script_id=$1 AND ($2::bigint IS NULL OR revision{comparison}$2)
            ORDER BY revision {order} LIMIT $3"
        );
        let rows = sqlx::query_as::<_, (Uuid, i32, i32, String, DateTime<Utc>)>(&query)
            .bind(script)
            .bind(after)
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let next = rows
            .last()
            .filter(|_| rows.len() == usize::from(limit))
            .map(|row| row.1);
        let items = rows
            .into_iter()
            .map(|(id, rev, schema, hash, created)| version_view(id, rev, schema, &hash, created))
            .collect::<Vec<_>>();
        Ok(json!({"items":items,"next_after_revision":next}))
    }

    pub(crate) async fn version(&self, script: Uuid, version: Uuid) -> Result<Value, Error> {
        let (revision,schema,hash,created,manifest)=sqlx::query_as::<_,(i32,i32,String,DateTime<Utc>,Value)>(
            "SELECT revision,schema_version,manifest_hash,created_at,manifest FROM maa_script_versions
             WHERE id=$1 AND script_id=$2",
        ).bind(version).bind(script).fetch_optional(&self.pool).await?.ok_or(VERSION_MISSING)?;
        let mut response = version_view(version, revision, schema, &hash, created);
        response["script_id"] = json!(script);
        response["manifest"] = manifest;
        Ok(response)
    }

    pub(crate) async fn referrers(
        &self,
        script: Uuid,
        after: Option<Uuid>,
        limit: u8,
    ) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        script_row(&mut tx, script, false).await?;
        let mut rows = referrers(&mut tx, script, after, usize::from(limit) + 1).await?;
        tx.commit().await?;
        let next = (rows.len() > usize::from(limit)).then(|| rows[usize::from(limit) - 1].0);
        rows.truncate(usize::from(limit));
        Ok(json!({"items":referrer_view(rows),"next_after_id":next}))
    }
}

async fn script_page(
    tx: &mut Transaction<'_, Postgres>,
    query: &str,
    binding: Option<Uuid>,
    after: Option<Uuid>,
    limit: u8,
) -> Result<Value, Error> {
    let rows = sqlx::query(query)
        .bind(binding)
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(&mut **tx)
        .await?;
    let scripts = rows
        .iter()
        .map(Script::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    let next = scripts
        .last()
        .filter(|_| scripts.len() == usize::from(limit))
        .map(|item| item.id);
    Ok(json!({"items":scripts.iter().map(Script::view).collect::<Vec<_>>(),"next_after_id":next}))
}

fn version_view(id: Uuid, revision: i32, schema: i32, hash: &str, created: DateTime<Utc>) -> Value {
    json!({"script_version_id":id,"revision":revision,"schema_version":schema,"manifest_hash":hash,"created_at":timestamp(created,true)})
}

pub(super) type Referrer = (Uuid, String, Vec<i32>);

pub(super) async fn referrers(
    tx: &mut Transaction<'_, Postgres>,
    script: Uuid,
    after: Option<Uuid>,
    limit: usize,
) -> Result<Vec<Referrer>, sqlx::Error> {
    sqlx::query_as(
        "SELECT s.id,s.name,array_agg(DISTINCT r.step_index ORDER BY r.step_index)
         FROM maa_script_references r JOIN maa_script_versions v ON v.id=r.source_version_id
         JOIN maa_scripts s ON s.id=v.script_id
         WHERE r.target_script_id=$1 AND s.deleted_at IS NULL AND ($2::uuid IS NULL OR s.id>$2)
           AND (v.id IN (s.current_version_id,s.candidate_version_id) OR EXISTS(
                SELECT 1 FROM maa_strategy_modules m JOIN maa_strategies st ON st.current_version_id=m.strategy_version_id
                 WHERE st.deleted_at IS NULL AND m.script_version_id=v.id))
         GROUP BY s.id,s.name ORDER BY s.id LIMIT $3",
    ).bind(script).bind(after).bind(limit as i64).fetch_all(&mut **tx).await
}

pub(super) fn referrer_view(rows: Vec<Referrer>) -> Vec<Value> {
    rows.into_iter()
        .map(|(id, name, steps)| json!({"script_id":id,"name":name,"step_indices":steps}))
        .collect()
}
