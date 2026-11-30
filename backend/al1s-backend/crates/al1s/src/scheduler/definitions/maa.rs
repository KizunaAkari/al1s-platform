use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use al1s_maa::{BlobReference, ScriptVersion, ValidationIssue, compile, manifest_hash};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{Definition, ResourceRef, invalid};
use crate::package::CapabilityRequirements;
use crate::quick_tests::{Error as QuickError, VALIDATOR_VERSION};

#[cfg(test)]
#[path = "../../../../../../../automation-tests/rust/maa_materialization.rs"]
mod maa_materialization;

pub(crate) type ScriptRow = (Uuid, Uuid, String, String, String, Uuid, Value, String);
type Module = (i32, String, i32, Uuid, Uuid);

pub(super) fn identity(content: &str) -> Result<(&str, Uuid), sqlx::Error> {
    let (kind, data) = content
        .split_once(':')
        .ok_or_else(|| invalid("invalid Maa identity"))?;
    if !matches!(kind, "script" | "strategy") {
        return Err(invalid("invalid Maa identity"));
    }
    let id = data
        .parse()
        .map_err(|_| invalid("invalid Maa content UUID"))?;
    Ok((kind, id))
}

pub(super) async fn resolve(pool: &PgPool, content: &str) -> Result<Definition, sqlx::Error> {
    let (kind, id) = identity(content)?;
    let mut tx = pool.begin().await?;
    let result = if kind == "script" {
        let mut scripts = current_scripts(&mut tx, &[id]).await?;
        let root = scripts
            .pop()
            .filter(|row| row.2 != "standard" && row.3 == "active")
            .ok_or_else(|| invalid("published Maa script is unavailable"))?;
        let application = root.1;
        let key = format!("recovery:{}", root.5);
        let revision = format!("script-version:{}", root.5);
        let compiled = closure(&mut tx, vec![root], application).await?;
        compiled.finish(
            revision,
            json!({"schema_version":1,"definition_type":"script",
            "script_id":id,"entry_definition_key":key}),
            application,
        )
    } else {
        strategy(&mut tx, id).await
    }?;
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn quick_candidate(
    pool: &PgPool,
    script: Uuid,
    version: Uuid,
) -> Result<Value, QuickError> {
    let mut tx = pool.begin().await?;
    let owner = sqlx::query_as::<_, (Uuid, String, String, String)>(
        "SELECT application_id,script_type,status,name FROM maa_scripts
         WHERE id=$1 AND deleted_at IS NULL AND (candidate_version_id=$2 OR current_version_id=$2)",
    )
    .bind(script)
    .bind(version)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(QuickError::execution(
        404,
        "maa_script_candidate_not_found",
        "Maa Script Candidate not found",
    ))?;
    let (manifest, hash) = sqlx::query_as::<_, (Value, String)>(
        "SELECT manifest,manifest_hash FROM maa_script_versions WHERE id=$1 AND script_id=$2",
    )
    .bind(version)
    .bind(script)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(QuickError::execution(
        409,
        "maa_candidate_version_missing",
        "Maa candidate version is unavailable",
    ))?;
    let passed = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM maa_script_qualification_receipts WHERE script_version_id=$1
         AND manifest_hash=$2 AND kind='static_check' AND status='passed' AND executor_version=$3)",
    )
    .bind(version)
    .bind(&hash)
    .bind(VALIDATOR_VERSION)
    .fetch_one(&mut *tx)
    .await?;
    if !passed {
        return Err(QuickError::execution(
            409,
            "maa_candidate_static_check_required",
            "Maa candidate must pass the current static validator before quick testing",
        ));
    }
    let (application, kind, status, name) = owner;
    let compiled = closure(
        &mut tx,
        vec![(
            script,
            application,
            kind,
            status,
            name,
            version,
            manifest,
            hash.clone(),
        )],
        application,
    )
    .await
    .map_err(|error| match error {
        sqlx::Error::Protocol(message) => {
            let (code, detail) = recovery_problem(&message).unwrap_or((
                "maa_candidate_definition_unavailable",
                "Maa candidate cannot be compiled",
            ));
            QuickError::execution(409, code, detail)
        }
        other => other.into(),
    })?;
    let definition = compiled.finish(
        format!("candidate-version:{version}"),
        json!({
            "schema_version":1,"definition_type":"quick_test","formal_execution":false,
            "script_id":script,"candidate_version_id":version,"candidate_manifest_hash":hash,
            "entry_definition_key":format!("recovery:{version}"),
        }),
        application,
    )?;
    tx.commit().await?;
    Ok(
        json!({"revision_id":definition.revision,"schema_version":1,"manifest_hash":definition.hash,
      "manifest":definition.manifest,"capability_requirements":definition.capability,
      "blobs":definition.blobs.iter().map(|b|json!({
          "blob_id":b.blob_id,"resource_key":b.key,"role":b.role
      })).collect::<Vec<_>>()}),
    )
}

async fn strategy(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Definition, sqlx::Error> {
    let (application, version, hash, manifest) = sqlx::query_as::<_, (Uuid, Uuid, String, Value)>(
        "SELECT s.application_id,v.id,v.manifest_hash,v.manifest FROM maa_strategies s
           JOIN maa_strategy_versions v ON v.id=s.current_version_id AND v.strategy_id=s.id
         WHERE s.id=$1 AND s.deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| invalid("published Maa strategy is unavailable"))?;
    let modules = sqlx::query_as::<_, Module>(
        "SELECT m.position,m.module_role,m.wait_after_ms,m.script_version_id,v.script_id
         FROM maa_strategy_modules m JOIN maa_script_versions v ON v.id=m.script_version_id
         WHERE m.strategy_version_id=$1 ORDER BY m.position",
    )
    .bind(version)
    .fetch_all(&mut **tx)
    .await?;
    let defaults = manifest
        .get("default_parameters")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !defaults.is_object() {
        return Err(invalid("invalid Maa strategy defaults"));
    }
    verify_manifest(application, &modules, &defaults, &hash)?;
    let ids: BTreeSet<_> = modules.iter().map(|module| module.4).collect();
    let scripts = current_scripts(tx, &ids.iter().copied().collect::<Vec<_>>()).await?;
    if scripts.len() != ids.len() || scripts.iter().any(|row| row.2 == "standard") {
        return Err(invalid("strategy script version unavailable"));
    }
    let versions: BTreeMap<_, _> = scripts.iter().map(|row| (row.0, row.5)).collect();
    let (revision, manifest) = strategy_wire(id, version, &hash, defaults, &modules, &versions)?;
    closure(tx, scripts, application)
        .await?
        .finish(revision, manifest, application)
}

fn verify_manifest(
    application: Uuid,
    modules: &[Module],
    defaults: &Value,
    hash: &str,
) -> Result<(), sqlx::Error> {
    let expected = json!({"schema_version":1,"application_id":application,"default_parameters":defaults,
       "modules":modules.iter().map(|(position,role,wait,version,_)| json!({
          "position":position,"role":role,"script_version_id":version,"wait_after_ms":wait
       })).collect::<Vec<_>>()});
    if manifest_hash(&expected) != hash {
        return Err(invalid("Maa strategy immutable manifest mismatch"));
    }
    Ok(())
}

fn strategy_wire(
    id: Uuid,
    version: Uuid,
    hash: &str,
    defaults: Value,
    modules: &[Module],
    versions: &BTreeMap<Uuid, Uuid>,
) -> Result<(String, Value), sqlx::Error> {
    let mut current_ids = Vec::with_capacity(modules.len());
    let mut body = Vec::with_capacity(modules.len());
    for (position, role, wait, _, script) in modules {
        let current = versions
            .get(script)
            .ok_or_else(|| invalid("strategy current script unavailable"))?;
        current_ids.push(*current);
        body.push(json!({"position":position,"role":role,"wait_after_ms":wait,"definition_key":format!("recovery:{current}")}));
    }
    let identity =
        manifest_hash(&json!({"strategy_version_id":version,"script_versions":current_ids}));
    Ok((
        format!("strategy-save:{identity}"),
        json!({"schema_version":1,"definition_type":"strategy",
        "strategy_id":id,"strategy_version_id":version,"strategy_manifest_hash":hash,
        "default_parameters":defaults,"modules":body}),
    ))
}

async fn current_scripts(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[Uuid],
) -> Result<Vec<ScriptRow>, sqlx::Error> {
    sqlx::query_as::<_,ScriptRow>(
        "SELECT s.id,s.application_id,s.script_type,s.status,s.name,v.id,v.manifest,v.manifest_hash
           FROM maa_scripts s JOIN maa_script_versions v ON v.id=s.current_version_id AND v.script_id=s.id
         WHERE s.id=ANY($1) AND s.deleted_at IS NULL",
    ).bind(ids).fetch_all(&mut **tx).await
}

fn recovery_targets(manifest: &Value) -> Vec<Uuid> {
    manifest
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|step| {
            let retry = step.get("failure_retry")?;
            if retry.get("enabled")?.as_bool() != Some(true) {
                return None;
            }
            retry.get("process_script_id")?.as_str()?.parse().ok()
        })
        .collect()
}

fn reject_cycles(graph: &BTreeMap<Uuid, Vec<Uuid>>) -> Result<(), sqlx::Error> {
    let mut incoming: BTreeMap<_, usize> = graph.keys().map(|id| (*id, 0)).collect();
    for target in graph.values().flatten() {
        *incoming
            .get_mut(target)
            .ok_or_else(|| invalid("Maa recovery target unresolved"))? += 1;
    }
    let mut queue: VecDeque<_> = incoming
        .iter()
        .filter_map(|(id, count)| (*count == 0).then_some(*id))
        .collect();
    let mut visited = 0;
    while let Some(node) = queue.pop_front() {
        visited += 1;
        for target in &graph[&node] {
            let count = incoming.get_mut(target).expect("validated graph target");
            *count -= 1;
            if *count == 0 {
                queue.push_back(*target);
            }
        }
    }
    if visited != graph.len() {
        return Err(invalid("Maa recovery script cycle"));
    }
    Ok(())
}

struct Compiled {
    definitions: Map<String, Value>,
    providers: BTreeSet<String>,
    references: Vec<ResourceRef>,
}

impl Compiled {
    fn finish(
        self,
        revision: String,
        mut manifest: Value,
        application: Uuid,
    ) -> Result<Definition, sqlx::Error> {
        manifest["definitions"] = Value::Object(self.definitions);
        Definition::new(
            revision,
            manifest,
            CapabilityRequirements {
                provider_keys: self.providers.into_iter().collect(),
                requires_target_device: true,
                ..CapabilityRequirements::default()
            },
            self.references,
            Some(application),
        )
    }
}

async fn closure(
    tx: &mut Transaction<'_, Postgres>,
    roots: Vec<ScriptRow>,
    application: Uuid,
) -> Result<Compiled, sqlx::Error> {
    let (scripts, order) = load_closure(tx, roots, application).await?;
    compile_closure(tx, scripts, order).await
}

pub(crate) async fn candidate_recovery(
    tx: &mut Transaction<'_, Postgres>,
    root: ScriptRow,
) -> Result<Option<ValidationIssue>, sqlx::Error> {
    let app = root.1;
    match load_closure(tx, vec![root], app).await {
        Ok(_) => Ok(None),
        Err(sqlx::Error::Protocol(message)) => {
            let Some((code, message)) = recovery_problem(&message) else {
                return Err(sqlx::Error::Protocol(message));
            };
            Ok(Some(ValidationIssue {
                code,
                message,
                pointer: "/steps".into(),
            }))
        }
        Err(other) => Err(other),
    }
}

fn recovery_problem(message: &str) -> Option<(&'static str, &'static str)> {
    Some(match message {
        "Maa recovery chain is too deep" => (
            "failure_retry_depth_exceeded",
            "Failure retry process chain is too deep",
        ),
        "Maa recovery script cycle" => (
            "failure_retry_cycle",
            "Failure retry process scripts contain a cycle",
        ),
        "Maa recovery process is missing" => (
            "failure_retry_process_missing",
            "Failure retry process script does not exist",
        ),
        "Maa recovery version is missing" => (
            "failure_retry_version_missing",
            "Failure retry process version is unavailable",
        ),
        "published Maa recovery process is unavailable" => (
            "failure_retry_process_unavailable",
            "Failure retry must reference a published process script in the same application",
        ),
        _ => return None,
    })
}

async fn load_closure(
    tx: &mut Transaction<'_, Postgres>,
    roots: Vec<ScriptRow>,
    application: Uuid,
) -> Result<(BTreeMap<Uuid, ScriptRow>, Vec<Uuid>), sqlx::Error> {
    let mut order: Vec<_> = roots.iter().map(|row| row.0).collect();
    let mut scripts: BTreeMap<_, _> = roots.into_iter().map(|row| (row.0, row)).collect();
    let mut graph: BTreeMap<_, _> = scripts
        .iter()
        .map(|(id, row)| (*id, recovery_targets(&row.6)))
        .collect();
    for depth in 0..=20 {
        let pending: BTreeSet<_> = graph
            .values()
            .flatten()
            .filter(|id| !scripts.contains_key(*id))
            .copied()
            .collect();
        if pending.is_empty() {
            break;
        }
        if depth == 20 {
            return Err(invalid("Maa recovery chain is too deep"));
        }
        let loaded=sqlx::query_as::<_,(Uuid,Uuid,String,String,String,Option<Uuid>,Option<Value>,Option<String>)>(
            "SELECT s.id,s.application_id,s.script_type,s.status,s.name,s.current_version_id,v.manifest,v.manifest_hash
               FROM maa_scripts s LEFT JOIN maa_script_versions v ON v.id=s.current_version_id AND v.script_id=s.id
               WHERE s.id=ANY($1) AND s.deleted_at IS NULL",
        ).bind(pending.iter().copied().collect::<Vec<_>>()).fetch_all(&mut **tx).await?;
        if loaded.len() != pending.len() {
            return Err(invalid("Maa recovery process is missing"));
        }
        if loaded.iter().any(|r| {
            r.1 != application || r.2 != "module_process" || r.3 != "active" || r.5.is_none()
        }) {
            return Err(invalid("published Maa recovery process is unavailable"));
        }
        for (id, app, kind, status, name, version, manifest, hash) in loaded {
            let (Some(version), Some(manifest), Some(hash)) = (version, manifest, hash) else {
                return Err(invalid("Maa recovery version is missing"));
            };
            order.push(id);
            graph.insert(id, recovery_targets(&manifest));
            scripts.insert(id, (id, app, kind, status, name, version, manifest, hash));
        }
    }
    reject_cycles(&graph)?;
    Ok((scripts, order))
}

async fn compile_closure(
    tx: &mut Transaction<'_, Postgres>,
    mut scripts: BTreeMap<Uuid, ScriptRow>,
    order: Vec<Uuid>,
) -> Result<Compiled, sqlx::Error> {
    let versions: Vec<_> = scripts.values().map(|row| row.5).collect();
    let rows = sqlx::query_as::<_, (Uuid, String, Uuid, String)>(
        "SELECT script_version_id,json_pointer,blob_id,resource_role FROM maa_script_version_blobs
         WHERE script_version_id=ANY($1) ORDER BY script_version_id,ordinal,json_pointer",
    )
    .bind(&versions)
    .fetch_all(&mut **tx)
    .await?;
    let mut bindings: HashMap<Uuid, Vec<BlobReference>> = HashMap::new();
    for (version, json_pointer, blob_id, resource_role) in rows {
        bindings.entry(version).or_default().push(BlobReference {
            json_pointer,
            blob_id,
            resource_role,
        });
    }
    let keys = scripts
        .values()
        .map(|row| (row.0, format!("recovery:{}", row.5)))
        .collect::<HashMap<_, _>>();
    let mut compiled = Compiled {
        definitions: Map::new(),
        providers: BTreeSet::new(),
        references: Vec::new(),
    };
    let mut seen = BTreeSet::new();
    for identity in order {
        let (id, _, _, _, name, version, manifest, hash) = scripts
            .remove(&identity)
            .expect("compiled Maa script belongs to the resolved closure");
        let refs = bindings
            .get(&version)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let script = compile(
            ScriptVersion {
                script_id: id,
                version_id: version,
                manifest: &manifest,
                manifest_hash: &hash,
            },
            refs,
            Some(&name),
            &keys,
        )
        .map_err(|error| invalid(error.code()))?;
        compiled
            .definitions
            .insert(keys[&id].clone(), script.definition);
        compiled
            .providers
            .extend(script.provider_keys.into_iter().map(str::to_owned));
        for reference in refs {
            let key = reference.resource_key();
            if seen.insert(key.clone()) {
                compiled.references.push(ResourceRef {
                    blob_id: reference.blob_id,
                    key,
                    role: reference.resource_role.clone(),
                });
            }
        }
    }
    Ok(compiled)
}
