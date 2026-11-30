use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    Error, Mutation, SCRIPT_FIELDS, Script, Store, application,
    applications::lock_device,
    documents::publish_document,
    mutations::{Reservation, normalize_name},
};
use crate::unicode::strip;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_editor_creation.rs"]
mod tests;

impl Store {
    pub(crate) async fn needs_application_icon(
        &self,
        device: Uuid,
        package: &str,
    ) -> Result<bool, Error> {
        Ok(sqlx::query_scalar::<_,bool>("SELECT a.id IS NOT NULL AND a.icon_png IS NULL
            FROM maa_application_devices b LEFT JOIN maa_applications a ON a.id=b.application_id AND a.deleted_at IS NULL
            WHERE b.device_id=$1 AND b.package_name=$2 AND b.deleted_at IS NULL")
            .bind(device).bind(package).fetch_optional(&self.pool).await?.unwrap_or(true))
    }

    pub(crate) async fn create_editor_script(
        &self,
        device: Uuid,
        package: &str,
        name: Option<&str>,
        icon: Option<Vec<u8>>,
        key: &str,
        correlation: Uuid,
    ) -> Result<Mutation, Error> {
        if package.is_empty() || package.len() > 255 {
            return Err(Error::maa(
                422,
                "invalid_foreground_package",
                "Invalid foreground package",
            ));
        }
        if name.is_some_and(|name| !(1..=255).contains(&strip(name).chars().count())) {
            return Err(Error::maa(
                422,
                "invalid_script_name",
                "Script name must be 1 to 255 characters",
            ));
        }
        let mut write = match Reservation::acquire(
            &self.pool,
            format!("maa.editor.create:{device}"),
            key,
            &json!({"device_id":device,"package_name":package,"name":name}),
        )
        .await?
        {
            Reservation::Replay(receipt) => return Ok(receipt),
            Reservation::Write(write) => write,
        };
        let (script, body) = create(&mut write.tx, device, package, name, icon, correlation)
            .await
            .map_err(creation_conflict)?;
        write
            .commit("maa_script", script, 201, body)
            .await
            .map_err(creation_conflict)
    }
}

async fn create(
    tx: &mut Transaction<'_, Postgres>,
    device: Uuid,
    package: &str,
    name: Option<&str>,
    icon: Option<Vec<u8>>,
    correlation: Uuid,
) -> Result<(Uuid, Value), Error> {
    lock_device(tx, device).await?;
    let existing = sqlx::query_scalar::<_, Uuid>(
        "SELECT application_id FROM maa_application_devices
        WHERE device_id=$1 AND package_name=$2 AND deleted_at IS NULL",
    )
    .bind(device)
    .bind(package)
    .fetch_optional(&mut **tx)
    .await?;
    let now = Utc::now();
    let draft = if let Some(app) = existing {
        let app_package = application(tx, app, true)
            .await
            .map_err(|error| match error {
                Error::Domain {
                    code: "application_not_found",
                    ..
                } => binding_invalid(),
                other => other,
            })?;
        if app_package != package {
            return Err(binding_invalid());
        }
        if let Some(icon) = icon {
            sqlx::query(
                "UPDATE maa_applications SET icon_png=$2,updated_at=$3,row_version=row_version+1
                WHERE id=$1 AND deleted_at IS NULL AND icon_png IS NULL",
            )
            .bind(app)
            .bind(icon)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        }
        let count=sqlx::query_scalar::<_,i64>("SELECT count(*) FROM maa_scripts
            WHERE application_id=$1 AND deleted_at IS NULL AND script_type IN ('module_start','module_end')")
            .bind(app).fetch_one(&mut **tx).await?;
        if count != 2 {
            return Err(Error::maa(
                409,
                "application_incomplete",
                "Category is missing a start or end script",
            ));
        }
        let name = if let Some(name) = name {
            strip(name).to_owned()
        } else {
            sqlx::query_scalar::<_,String>("SELECT candidate.name FROM generate_series(1,10000) n(number)
                CROSS JOIN LATERAL (SELECT CASE WHEN n.number=1 THEN '过程脚本' ELSE '过程脚本 '||n.number END AS name) candidate
                WHERE NOT EXISTS(SELECT 1 FROM maa_scripts s WHERE s.application_id=$1 AND s.deleted_at IS NULL
                    AND s.normalized_name=candidate.name) ORDER BY n.number LIMIT 1")
                .bind(app).fetch_optional(&mut **tx).await?.ok_or(Error::maa(409,"script_limit","Too many process scripts"))?
        };
        let normalized = normalize_name(&name)?;
        let conflict = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM maa_scripts
            WHERE application_id=$1 AND normalized_name=$2 AND deleted_at IS NULL)",
        )
        .bind(app)
        .bind(&normalized)
        .fetch_one(&mut **tx)
        .await?;
        if conflict {
            return Err(Error::maa(
                409,
                "script_name_conflict",
                "A script with this name already exists",
            ));
        }
        add_draft(tx, app, &name, &normalized, "module_process", now).await?
    } else {
        let app = Uuid::new_v4();
        sqlx::query("INSERT INTO maa_applications (id,package_name,display_name,icon_png,created_at,updated_at,row_version)
            VALUES ($1,$2,$2,$3,$4,$4,1)").bind(app).bind(package).bind(icon).bind(now).execute(&mut **tx).await?;
        sqlx::query("INSERT INTO maa_application_devices (id,application_id,device_id,package_name,created_at)
            VALUES (gen_random_uuid(),$1,$2,$3,$4)").bind(app).bind(device).bind(package).bind(now).execute(&mut **tx).await?;
        let start = add_draft(tx, app, "开始脚本", "开始脚本", "module_start", now).await?;
        let end = add_draft(tx, app, "结束脚本", "结束脚本", "module_end", now).await?;
        let manifest = default_end_manifest(package);
        publish_document(
            tx,
            &end,
            package,
            1,
            manifest,
            (correlation, now, "editor_category_default_end"),
        )
        .await?;
        start
    };
    Ok((
        draft.id,
        json!({"script_id":draft.id,"application_id":draft.application,"package_name":package,
        "script_type":draft.kind,"created_category":existing.is_none()}),
    ))
}

async fn add_draft(
    tx: &mut Transaction<'_, Postgres>,
    app: Uuid,
    name: &str,
    normalized: &str,
    kind: &str,
    now: DateTime<Utc>,
) -> Result<Script, Error> {
    let query=format!("INSERT INTO maa_scripts AS s (id,application_id,name,normalized_name,script_type,status,created_at,updated_at,row_version)
        VALUES (gen_random_uuid(),$1,$2,$3,$4,'validation_pending',$5,$5,1) RETURNING {SCRIPT_FIELDS}");
    let row = sqlx::query(&query)
        .bind(app)
        .bind(name)
        .bind(normalized)
        .bind(kind)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    Ok(Script::from_row(&row)?)
}

fn binding_invalid() -> Error {
    Error::maa(
        409,
        "application_binding_invalid",
        "Bound category is unavailable",
    )
}

fn default_end_manifest(package: &str) -> Value {
    json!({"version":2,"script_type":"module_end","steps":[{"action":"cleanup"}],
        "cleanup_on_finish":true,"target":{"application_package":package}})
}

fn creation_conflict(error: Error) -> Error {
    if matches!(&error,Error::Database(db) if db.as_database_error().and_then(|d|d.code()).is_some_and(|code|code.starts_with("23")))
    {
        Error::maa(
            409,
            "editor_create_conflict",
            "Category or script changed concurrently; refresh and retry",
        )
    } else {
        error
    }
}
