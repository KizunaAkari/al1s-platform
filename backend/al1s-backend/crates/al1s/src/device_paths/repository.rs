use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::{Postgres, Row, Transaction, types::Json};
use uuid::Uuid;

use super::{
    Authority, Error, HEARTBEAT_WINDOW, Kind, OBSERVATION_WINDOW, Observation, Path, PathView,
    Phase, State, View,
};

pub(super) async fn lock_targets(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[Uuid],
) -> Result<Vec<(Uuid, Option<Uuid>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id,managing_terminal_id FROM target_devices
         WHERE id=ANY($1) AND deleted_at IS NULL ORDER BY id FOR UPDATE",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await
}

pub(super) async fn record_observations(
    tx: &mut Transaction<'_, Postgres>,
    terminal: Uuid,
    items: &[Observation],
    ids: &[Uuid],
    locked_count: usize,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let kind = sqlx::query_scalar::<_, String>(
        "SELECT terminal_type FROM terminals WHERE id=$1 AND deleted_at IS NULL",
    )
    .bind(terminal)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Conflict(
        "terminal_unavailable",
        "Terminal is unavailable",
    ))?;
    let kind = Kind::decode(&kind)?;
    let bound = sqlx::query_scalar::<_, i64>(
        "SELECT count(DISTINCT target_device_id) FROM target_device_identifiers
         WHERE target_device_id=ANY($1) AND source_terminal_id=$2 AND source_type=$3
           AND deleted_at IS NULL",
    )
    .bind(ids)
    .bind(terminal)
    .bind(kind.source())
    .fetch_one(&mut **tx)
    .await?;
    if locked_count != ids.len() || bound != ids.len() as i64 {
        return Err(Error::Conflict(
            "path_not_associated",
            "Explicit device association required",
        ));
    }
    let updated = sqlx::query(
        "INSERT INTO device_paths AS path (device_id,kind,terminal_id,instance_id,observed_at,
           control_ready,ready_count,authority_protocol,row_version)
         SELECT o.device_id,$2,$3,o.instance_id,$4,o.control_ready,o.control_ready::int,1,2
         FROM jsonb_to_recordset($1) AS o(device_id uuid,instance_id uuid,control_ready boolean)
         ORDER BY o.device_id
         ON CONFLICT (device_id,kind) DO UPDATE SET instance_id=excluded.instance_id,
           observed_at=excluded.observed_at,control_ready=excluded.control_ready,
           ready_count=CASE WHEN path.instance_id=excluded.instance_id AND path.control_ready
                               AND path.observed_at >= $5 AND excluded.control_ready
                            THEN least(2,path.ready_count+1) ELSE excluded.ready_count END,
           authority_protocol=1,row_version=path.row_version+1
         WHERE path.terminal_id=excluded.terminal_id",
    )
    .bind(Json(items))
    .bind(kind.as_str())
    .bind(terminal)
    .bind(now)
    .bind(now - OBSERVATION_WINDOW)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() != items.len() as u64 {
        return Err(Error::Conflict(
            "path_terminal_conflict",
            "Connection is already associated",
        ));
    }
    Ok(())
}

pub(super) async fn states(
    tx: &mut Transaction<'_, Postgres>,
    targets: Vec<(Uuid, Option<Uuid>)>,
    now: DateTime<Utc>,
) -> Result<BTreeMap<Uuid, State>, sqlx::Error> {
    if targets.is_empty() {
        return Ok(BTreeMap::new());
    }
    let ids: Vec<_> = targets.iter().map(|(id, _)| *id).collect();
    let managers: HashMap<_, _> = targets.into_iter().collect();
    sqlx::query(
        "INSERT INTO device_authorities (device_id,holder_terminal_id,generation,state,require_ocr,row_version,updated_at)
         SELECT id,managing_terminal_id,1,CASE WHEN managing_terminal_id IS NULL THEN 'released' ELSE 'active' END,
            false,1,$2 FROM target_devices WHERE id=ANY($1) ORDER BY id
         ON CONFLICT (device_id) DO NOTHING",
    ).bind(&ids).bind(now).execute(&mut **tx).await?;
    let rows=sqlx::query(
        "SELECT a.device_id,a.holder_terminal_id,a.instance_id,a.requested_terminal_id,a.generation,
                a.state,a.require_ocr,
           (EXISTS(SELECT 1 FROM executions x WHERE x.target_device_id=a.device_id
                AND x.status IN ('waiting','queued','running'))
             OR EXISTS(SELECT 1 FROM offline_start_permits o WHERE o.target_device_id=a.device_id AND o.status='issued')
             OR EXISTS(SELECT 1 FROM maa_quick_test_sessions q WHERE q.target_device_id=a.device_id
                         AND q.status IN ('issued','claimed'))) AS pending_control,
           EXISTS(SELECT 1 FROM interactive_sessions e WHERE e.device_id=a.device_id
                    AND e.status IN ('pending','active','closing')) AS editor_open,
           EXISTS(SELECT 1 FROM interactive_sessions e WHERE e.device_id=a.device_id
                    AND e.status='pending' AND e.terminal_id=a.holder_terminal_id) AS pending_editor_same_holder
         FROM device_authorities a WHERE a.device_id=ANY($1) ORDER BY a.device_id FOR UPDATE OF a",
    ).bind(&ids).fetch_all(&mut **tx).await?;
    let mut result = BTreeMap::new();
    for row in rows {
        let a = Authority {
            device_id: row.try_get("device_id")?,
            holder_terminal_id: row.try_get("holder_terminal_id")?,
            instance_id: row.try_get("instance_id")?,
            requested_terminal_id: row.try_get("requested_terminal_id")?,
            generation: row.try_get("generation")?,
            state: Phase::decode(row.try_get("state")?)?,
            require_ocr: row.try_get("require_ocr")?,
        };
        result.insert(
            a.device_id,
            State {
                authority: a,
                before: a,
                manager: managers[&a.device_id],
                paths: vec![],
                pending_control: row.try_get("pending_control")?,
                editor_open: row.try_get("editor_open")?,
                pending_editor_same_holder: row.try_get("pending_editor_same_holder")?,
            },
        );
    }
    let rows = sqlx::query(
        "SELECT p.device_id,p.terminal_id,p.kind,p.instance_id,p.observed_at,t.last_seen_at,
              p.ready_count,(p.control_ready AND t.acceptance_status='accepting') AS control_ready,
              p.authority_protocol,c.provider_keys
         FROM device_paths p JOIN terminals t ON t.id=p.terminal_id AND t.deleted_at IS NULL
         LEFT JOIN terminal_capability_profiles c ON c.id=t.current_capability_profile_id
         WHERE p.device_id=ANY($1) AND p.instance_id IS NOT NULL
             AND p.observed_at IS NOT NULL AND t.last_seen_at IS NOT NULL",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    for row in rows {
        let device = row.try_get::<Uuid, _>("device_id")?;
        result
            .get_mut(&device)
            .expect("path target has authority")
            .paths
            .push(Path {
                terminal: row.try_get("terminal_id")?,
                kind: Kind::decode(row.try_get("kind")?)?,
                instance: row.try_get("instance_id")?,
                observed: row.try_get("observed_at")?,
                heartbeat: row.try_get("last_seen_at")?,
                ready_count: row.try_get("ready_count")?,
                control_ready: row.try_get("control_ready")?,
                protocol: row.try_get("authority_protocol")?,
                providers: row
                    .try_get::<Option<Json<Vec<String>>>, _>("provider_keys")?
                    .map(|keys| keys.0)
                    .unwrap_or_default(),
            });
    }
    Ok(result)
}

pub(super) async fn save(
    tx: &mut Transaction<'_, Postgres>,
    states: &BTreeMap<Uuid, State>,
    actor: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let changed: Vec<_> = states
        .values()
        .filter(|s| s.authority != s.before)
        .map(|s| s.authority)
        .collect();
    if !changed.is_empty() {
        sqlx::query(
            "WITH input AS (
               SELECT * FROM jsonb_to_recordset($1) AS next(device_id uuid,holder_terminal_id uuid,
                  instance_id uuid,requested_terminal_id uuid,generation int,state text,require_ocr boolean)
             ), changed AS (
               UPDATE device_authorities a SET holder_terminal_id=i.holder_terminal_id,instance_id=i.instance_id,
                  requested_terminal_id=i.requested_terminal_id,generation=i.generation,state=i.state,
                  require_ocr=i.require_ocr,row_version=a.row_version+1,updated_at=$3
               FROM input i WHERE i.device_id=a.device_id
               RETURNING a.device_id,a.generation,a.holder_terminal_id,a.state
             ), events AS MATERIALIZED (
               SELECT device_id,gen_random_uuid() AS correlation,
                  jsonb_build_object('device_id',device_id,'generation',generation,
                       'holder_terminal_id',holder_terminal_id,'state',state) AS payload FROM changed
             ), published AS (
               INSERT INTO outbox_events (id,event_type,schema_version,aggregate_type,aggregate_id,
                   correlation_id,occurred_at,payload,status,attempt_count,available_at,row_version,owner_module)
               SELECT gen_random_uuid(),'target_device.authority_changed.v1',1,'target_device',device_id,
                   correlation,$3,payload,'pending',0,$3,1,'maa' FROM events
             )
             INSERT INTO audit_logs (id,actor_type,actor_id,action,target_type,target_id,
                                     correlation_id,details,owner_module)
             SELECT gen_random_uuid(),CASE WHEN $2::uuid IS NULL THEN 'system' ELSE 'terminal' END,$2,
                   'target_device.authority.change','target_device',device_id,correlation,payload,'maa'
             FROM events",
        ).bind(Json(changed)).bind(actor).bind(now).execute(&mut **tx).await?;
    }
    let mut managers = Vec::new();
    for state in states.values() {
        let a = state.authority;
        if a.state != Phase::Active || a.holder_terminal_id == state.manager {
            continue;
        }
        let mut version = i32::from(a != state.before);
        let mode = if let Some(holder) = a.holder_terminal_id {
            version += 1;
            state
                .paths
                .iter()
                .find(|path| path.terminal == holder)
                .ok_or_else(|| {
                    sqlx::Error::Protocol("active device holder is missing its path".into())
                })?
                .kind
                .mode()
        } else {
            if version == 0 {
                continue;
            }
            "unassigned"
        };
        managers.push(json!({
            "device_id":a.device_id,"terminal_id":a.holder_terminal_id,"mode":mode,"version":version,
        }));
    }
    if !managers.is_empty() {
        sqlx::query(
            "UPDATE target_devices d SET mode=i.mode,managing_terminal_id=i.terminal_id,
                updated_at=CASE WHEN i.terminal_id IS NULL THEN d.updated_at ELSE $2 END,
                row_version=d.row_version+i.version
             FROM jsonb_to_recordset($1) AS i(device_id uuid,terminal_id uuid,mode text,version int)
             WHERE i.device_id=d.id",
        )
        .bind(Json(managers))
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

pub(super) async fn view(
    tx: &mut Transaction<'_, Postgres>,
    device: Uuid,
    now: DateTime<Utc>,
) -> Result<View, Error> {
    let (holder, phase, generation) = sqlx::query_as::<_, (Option<Uuid>, String, i32)>(
        "SELECT d.managing_terminal_id,coalesce(a.state,'active'),coalesce(a.generation,0)
         FROM target_devices d LEFT JOIN device_authorities a ON a.device_id=d.id
         WHERE d.id=$1 AND d.deleted_at IS NULL",
    )
    .bind(device)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Missing)?;
    let rows = sqlx::query(
        "SELECT p.kind,p.terminal_id,t.display_name,p.control_ready,p.observed_at,
                p.ready_count,p.authority_protocol,t.last_seen_at,t.service_status
         FROM device_paths p JOIN terminals t ON t.id=p.terminal_id
         WHERE p.device_id=$1 AND t.deleted_at IS NULL ORDER BY p.kind",
    )
    .bind(device)
    .fetch_all(&mut **tx)
    .await?;
    let mut paths = Vec::with_capacity(rows.len());
    for row in rows {
        let observed_at = row.try_get::<Option<DateTime<Utc>>, _>("observed_at")?;
        let online = row.try_get::<&str, _>("service_status")? == "online"
            && row
                .try_get::<Option<DateTime<Utc>>, _>("last_seen_at")?
                .is_some_and(|heartbeat| heartbeat >= now - HEARTBEAT_WINDOW);
        paths.push(PathView {
            kind: Kind::decode(row.try_get("kind")?)?,
            terminal_id: row.try_get("terminal_id")?,
            display_name: row.try_get("display_name")?,
            online,
            control_ready: online
                && observed_at.is_some_and(|observed| observed >= now - OBSERVATION_WINDOW)
                && row.try_get::<bool, _>("control_ready")?,
            observed_at,
            ready_count: row.try_get("ready_count")?,
            authority_protocol: row.try_get("authority_protocol")?,
        });
    }
    Ok(View {
        device_id: device,
        holder_terminal_id: holder,
        state: Phase::decode(&phase)?,
        generation,
        policy: "linux_first",
        paths,
    })
}
