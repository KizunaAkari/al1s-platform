use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use super::*;

#[path = "maa_archive_postgres.rs"]
mod archive;

pub(crate) async fn isolated_pool() -> PgPool {
    let url = std::env::var("AL1S_TEST_DATABASE_URL").expect("configure the isolated Maa database");
    let options = url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse::<PgConnectOptions>()
        .unwrap_or_else(|_| panic!("invalid isolated Maa database URL"));
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap_or_else(|_| panic!("cannot reach isolated Maa database"));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT version_num FROM public.alembic_version")
            .fetch_all(&pool)
            .await
            .unwrap()
            .len(),
        1
    );
    pool
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn publishes_strategy_revisions_and_serializes_retirement_with_task_creation() {
    use crate::scheduler::{control::Error as WorkError, lock_task_content};
    use std::time::Duration;

    let pool = isolated_pool().await;
    let store = Store::new(pool.clone());
    let [
        app,
        start,
        process,
        end,
        start_v,
        process_v,
        end_v,
        correlation,
        task,
        schedule,
    ] = std::array::from_fn(|_| Uuid::new_v4());
    let package = format!("com.example.strategy{}", app.simple());
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO maa_applications (id,package_name,display_name,created_at,updated_at,row_version)
        VALUES ($1,$2,'strategy fixture',now(),now(),1)").bind(app).bind(&package).execute(&mut *tx).await.unwrap();
    for (script, version, kind, step) in [
        (
            start,
            start_v,
            "module_start",
            json!({"action":"wait","seconds":1}),
        ),
        (
            process,
            process_v,
            "module_process",
            json!({"action":"wait","seconds":1}),
        ),
        (end, end_v, "module_end", json!({"action":"cleanup"})),
    ] {
        let manifest = json!({"version":2,"script_type":kind,"target":{"application_package":package},
            "cleanup_on_finish":kind=="module_end","steps":[step]});
        sqlx::query("INSERT INTO maa_scripts (id,application_id,name,normalized_name,script_type,status,created_at,updated_at,row_version)
            VALUES ($1,$2,$3,$3,$3,'validation_pending',now(),now(),1)").bind(script).bind(app).bind(kind).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO maa_script_versions (id,script_id,revision,schema_version,manifest_hash,manifest,created_at)
            VALUES ($1,$2,1,2,$3,$4,now())").bind(version).bind(script).bind(al1s_maa::manifest_hash(&manifest))
            .bind(manifest).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE maa_scripts SET current_version_id=$2,status='active' WHERE id=$1")
            .bind(script)
            .bind(version)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    let definition = |wait| {
        serde_json::from_value::<StrategyDefinition>(json!({"start_script_id":start,"end_script_id":end,
        "process_modules":[{"script_id":process,"wait_after_ms":wait},{"script_id":process}],"default_parameters":{"a":true}})).unwrap()
    };

    let created = store
        .create_strategy(app, "Original", definition(10), "create", correlation)
        .await
        .unwrap();
    let id =
        serde_json::from_value::<Uuid>(created.body["strategy"]["strategy_id"].clone()).unwrap();
    let version = serde_json::from_value::<Uuid>(
        created.body["published_version"]["strategy_version_id"].clone(),
    )
    .unwrap();
    assert_eq!(created.status, 201);
    assert_eq!(created.body["strategy"]["row_version"], 2);
    assert_eq!(
        created.body["modules"][2]["script_version_id"],
        json!(process_v)
    );
    assert!(
        store
            .create_strategy(app, " Original ", definition(10), "create", correlation)
            .await
            .unwrap()
            .replayed
    );
    assert!(matches!(
        store
            .create_strategy(app, "Ｏriginal", definition(10), "conflict", correlation)
            .await,
        Err(Error::Domain {
            code: "strategy_name_conflict",
            ..
        })
    ));
    let page = store.strategies(Some(app), None, 1).await.unwrap();
    assert_eq!(page["next_after_id"], json!(id));
    let edited = store.strategy_edit_definition(id).await.unwrap();
    assert_eq!(
        edited["definition"]["process_modules"][0],
        json!({"script_id":process,"wait_after_ms":10})
    );

    let unchanged = store
        .save_strategy(id, 2, definition(10), "unchanged", correlation)
        .await
        .unwrap();
    assert_eq!(unchanged.body["reused_version"], true);
    assert_eq!(unchanged.body["strategy"]["row_version"], 2);
    let updated = store
        .save_strategy(id, 2, definition(20), "new revision", correlation)
        .await
        .unwrap();
    assert_eq!(updated.body["published_version"]["revision"], 2);
    let republished = store
        .save_strategy(id, 3, definition(10), "prior revision", correlation)
        .await
        .unwrap();
    assert_eq!(
        republished.body["strategy"]["current_version_id"],
        json!(version)
    );
    assert_eq!(republished.body["reused_version"], true);
    let history = store.strategy_versions(id, Some(1), 1).await.unwrap();
    assert_eq!(history["next_after_revision"], 2);
    assert_eq!(
        store
            .rename_strategy(id, 4, "Renamed", "rename", correlation)
            .await
            .unwrap()
            .body["row_version"],
        5
    );
    assert!(matches!(
        store.delete_strategy(id, 4, "stale", correlation).await,
        Err(Error::Domain {
            code: "stale_strategy",
            ..
        })
    ));

    let content = format!("strategy:{id}");
    let mut task_tx = pool.begin().await.unwrap();
    let writer = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
        .fetch_one(&mut *task_tx)
        .await
        .unwrap();
    lock_task_content(&mut task_tx, "maa", &content)
        .await
        .unwrap();
    sqlx::query("INSERT INTO task_requests (id,idempotency_key,request_hash,name,task_type,lifecycle_status,source_module,
        logical_content_id,parameters,timeout_seconds,max_retries,record_video,created_at,row_version)
        VALUES ($1,$2,repeat('0',64),'strategy fixture','loop','active','maa',$3,'{}',60,0,false,now(),1)")
        .bind(task).bind(task.to_string()).bind(&content).execute(&mut *task_tx).await.unwrap();
    sqlx::query("INSERT INTO task_schedules(id,task_request_id,schedule_type,status,total_occurrences,repeat_count,row_version)
        VALUES ($1,$2,'loop','paused',1,1,1)").bind(schedule).bind(task).execute(&mut *task_tx).await.unwrap();
    sqlx::query("INSERT INTO plan_occurrences(id,task_request_id,schedule_id,ordinal,status,created_at,row_version)
        VALUES (gen_random_uuid(),$1,$2,1,'planned',now(),1)").bind(task).bind(schedule).execute(&mut *task_tx).await.unwrap();
    let deleting = tokio::spawn({
        let store = store.clone();
        async move { store.delete_strategy(id, 5, "retire", correlation).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(writer)
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("strategy retirement must wait for the transaction creating its schedule");
    task_tx.commit().await.unwrap();
    let blocked = tokio::time::timeout(Duration::from_secs(5), deleting)
        .await
        .unwrap()
        .unwrap();
    match blocked {
        Err(Error::Detailed {
            code: "strategy_has_active_schedules",
            context,
            ..
        }) => assert_eq!(context["active_schedule_count"], 1),
        _ => panic!("the committed planned occurrence must block retirement"),
    }

    sqlx::query("UPDATE plan_occurrences SET status='cancelled' WHERE schedule_id=$1")
        .bind(schedule)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store
            .delete_strategy(id, 5, "retire", correlation)
            .await
            .unwrap()
            .status,
        204
    );
    assert!(
        store
            .delete_strategy(id, 5, "retire", correlation)
            .await
            .unwrap()
            .replayed
    );
    assert!(store.strategy(id).await.is_err());
    assert_eq!(
        store.strategy_version(id, version).await.unwrap()["modules"][1]["wait_after_ms"],
        10
    );
    let mut later = pool.begin().await.unwrap();
    assert!(matches!(
        lock_task_content(&mut later, "maa", &content).await,
        Err(WorkError::Conflict("task_content_changed", _))
    ));
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn editor_keeps_immutable_versions_and_replays_committed_mutations() {
    let pool = isolated_pool().await;
    let [app, other_app, first, second, device, correlation] =
        std::array::from_fn(|_| Uuid::new_v4());
    let package = format!("com.example.catalog{}", app.simple());
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO target_devices (id,display_name,platform,mode,row_version)
                 VALUES ($1,'catalog fixture','android','unassigned',1)",
    )
    .bind(device)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO maa_applications (id,package_name,display_name,created_at,updated_at,row_version)
                 VALUES ($1,$2,'catalog fixture',now(),now(),1),($3,$2,'same package',now(),now(),1)")
        .bind(app).bind(&package).bind(other_app).execute(&mut *tx).await.unwrap();
    for (id, name) in [(first, "First"), (second, "Second")] {
        sqlx::query("INSERT INTO maa_scripts (id,application_id,name,normalized_name,script_type,status,created_at,updated_at,row_version)
                     VALUES ($1,$2,$3,lower($3),'module_process','validation_pending',now(),now(),1)")
            .bind(id).bind(app).bind(name).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();

    let store = Store::new(pool.clone());
    let binding = store
        .change_binding(app, device, true, "bind")
        .await
        .unwrap();
    let binding_replay = store
        .change_binding(app, device, true, "bind")
        .await
        .unwrap();
    assert!(binding_replay.replayed);
    assert_eq!(binding_replay.created_at, binding.created_at);
    assert_eq!(
        binding.body,
        json!({"application_id":app,"device_id":device})
    );
    assert!(matches!(
        store
            .change_binding(other_app, device, true, "conflict")
            .await,
        Err(Error::Domain {
            code: "application_binding_conflict",
            ..
        })
    ));
    assert_eq!(
        store.device_applications(device).await.unwrap(),
        json!([
        {"application_id":app,"package_name":package,"display_name":"catalog fixture"}])
    );
    assert_eq!(
        store.application_devices(app).await.unwrap()[0]["device_id"],
        json!(device)
    );
    assert_eq!(
        store.application_details(app).await.unwrap()["icon_data_url"],
        Value::Null
    );
    let drafts = store
        .scripts(Scope::Drafts(device), None, 10)
        .await
        .unwrap();
    assert_eq!(drafts["items"].as_array().unwrap().len(), 2);
    let document = |seconds| {
        serde_json::from_value::<DocumentInput>(json!({"device_id":device,
        "manifest":{"version":2,"script_type":"module_process","target":{"application_package":package},
            "cleanup_on_finish":false,"steps":[{"action":"wait","seconds":seconds}]}})).unwrap()
    };
    let saved = store
        .save_document(first, 1, document(1), "save", correlation)
        .await
        .unwrap();
    assert_eq!(saved.body["script"]["row_version"], 2);
    let first_version =
        serde_json::from_value::<Uuid>(saved.body["script"]["current_version_id"].clone()).unwrap();
    let replay = store
        .save_document(first, 1, document(1), "save", correlation)
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.body, saved.body);
    assert!(matches!(
        store
            .save_document(first, 1, document(2), "save", correlation)
            .await,
        Err(Error::Domain {
            code: "idempotency_key_conflict",
            ..
        })
    ));
    let same_version = store
        .save_document(first, 2, document(1), "same document", correlation)
        .await
        .unwrap();
    assert_eq!(same_version.body["script"]["row_version"], 3);
    assert_eq!(
        same_version.body["script"]["current_version_id"],
        json!(first_version)
    );
    let changed = store
        .save_document(first, 3, document(2), "new revision", correlation)
        .await
        .unwrap();
    assert_ne!(
        changed.body["script"]["current_version_id"],
        json!(first_version)
    );
    let source_version = store
        .save_document(second, 1, document(1), "save", correlation)
        .await
        .unwrap();
    let source_version =
        serde_json::from_value::<Uuid>(source_version.body["script"]["current_version_id"].clone())
            .unwrap();
    assert!(matches!(
        store.version(second, first_version).await,
        Err(Error::Domain {
            code: "script_version_not_found",
            ..
        })
    ));
    let newest = store.versions(first, None, 1, true).await.unwrap();
    assert_eq!(newest["next_after_revision"], 2);
    let older = store.versions(first, Some(2), 1, true).await.unwrap();
    assert_eq!(older["items"][0]["script_version_id"], json!(first_version));
    assert_eq!(
        store.versions(first, None, 2, false).await.unwrap()["items"][0]["revision"],
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM maa_script_qualification_receipts q
             JOIN maa_script_versions v ON v.id=q.script_version_id
             WHERE v.script_id=$1 AND q.kind='static_check' AND q.status='passed'"
        )
        .bind(first)
        .fetch_one(&pool)
        .await
        .unwrap(),
        2
    );

    assert!(matches!(
        store
            .rename(first, 3, "New name", "stale", correlation)
            .await,
        Err(Error::Domain {
            code: "stale_script",
            ..
        })
    ));
    let predecessor = Uuid::from_u128(app.as_u128() - 1);
    let application_page = store.applications(Some(predecessor), 1).await.unwrap();
    assert_eq!(application_page["items"][0]["script_count"], 2);
    assert_eq!(application_page["next_after_id"], json!(app));
    let renamed = store
        .rename(first, 4, " New name ", "rename", correlation)
        .await
        .unwrap();
    assert_eq!(renamed.body["name"], "New name");
    assert_eq!(renamed.body["row_version"], 5);
    store
        .reorder(app, second, first, Placement::Before, "sort", correlation)
        .await
        .unwrap();
    let page = store.scripts(Scope::Library(app), None, 1).await.unwrap();
    assert_eq!(page["next_after_id"], json!(second));
    let remaining = store
        .scripts(Scope::Library(app), Some(second), 1)
        .await
        .unwrap();
    assert_eq!(remaining["items"][0]["script_id"], json!(first));
    assert_eq!(remaining["items"][0]["row_version"], 5);

    sqlx::query(
        "INSERT INTO maa_script_references (source_version_id,step_index,target_script_id)
                 VALUES ($1,3,$2),($1,1,$2)",
    )
    .bind(source_version)
    .bind(first)
    .execute(&pool)
    .await
    .unwrap();
    let referrers = store.referrers(first, None, 1).await.unwrap();
    assert_eq!(
        referrers,
        json!({"items":[{"script_id":second,"name":"Second","step_indices":[1,3]}],"next_after_id":null})
    );
    assert!(matches!(
        store.delete_script(first, 5, "delete", correlation).await,
        Err(Error::Detailed {
            code: "script_in_use",
            ..
        })
    ));
    store
        .delete_script(second, 2, "delete", correlation)
        .await
        .unwrap();
    let deleted = store
        .delete_script(first, 5, "delete", correlation)
        .await
        .unwrap();
    assert_eq!(deleted.body, json!({"deleted":true}));
    assert!(
        store
            .delete_script(first, 5, "delete", correlation)
            .await
            .unwrap()
            .replayed
    );
    assert!(store.versions(first, None, 2, false).await.is_err());
    assert_eq!(
        store.version(first, first_version).await.unwrap()["manifest"]["steps"][0]["seconds"],
        1
    );
    store
        .change_binding(app, device, false, "unbind")
        .await
        .unwrap();
    assert!(
        store
            .change_binding(app, device, false, "unbind")
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(store.device_applications(device).await.unwrap(), json!([]));
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn category_deletion_rechecks_blockers_and_keeps_immutable_history() {
    let pool = isolated_pool().await;
    let [
        app,
        other,
        script,
        strategy,
        source,
        version,
        source_version,
        task,
        bad_task,
        correlation,
    ] = std::array::from_fn(|_| Uuid::new_v4());
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO maa_applications (id,package_name,display_name,icon_png,created_at,updated_at,row_version)
        VALUES ($1,'com.example.delete','Before',$3,now(),now(),1),($2,'com.example.other','Other',NULL,now(),now(),1)")
        .bind(app).bind(other).bind(&[137u8,80,78,71][..]).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO maa_scripts (id,application_id,name,normalized_name,script_type,status,created_at,updated_at,row_version)
        VALUES ($1,$2,'Held','held','module_process','validation_pending',now(),now(),1),
               ($3,$4,'Source','source','module_process','validation_pending',now(),now(),1)")
        .bind(script).bind(app).bind(source).bind(other).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO maa_strategies (id,application_id,name,normalized_name,status,created_at,updated_at,row_version)
        VALUES ($1,$2,'Plan','plan','active',now(),now(),1)")
        .bind(strategy).bind(app).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO maa_script_versions (id,script_id,revision,schema_version,manifest_hash,manifest,created_at)
        VALUES ($1,$2,1,2,repeat('b',64),$5,now()),($3,$4,1,2,repeat('c',64),$6,now())")
        .bind(version).bind(script).bind(source_version).bind(source)
        .bind(json!({"steps":[]})).bind(json!({"steps":[{"action":"wait","seconds":1,
             "failure_retry":{"enabled":true,"process_script_id":script}}]}))
        .execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE maa_scripts SET current_version_id=$2,status='active' WHERE id=$1")
        .bind(source)
        .bind(source_version)
        .execute(&mut *tx)
        .await
        .unwrap();
    for (id, identity) in [
        (
            task,
            format!("script:{}", script.to_string().to_ascii_uppercase()),
        ),
        (bad_task, "strategy:legacy-invalid".to_owned()),
    ] {
        sqlx::query("INSERT INTO task_requests (id,idempotency_key,request_hash,name,task_type,lifecycle_status,source_module,
            logical_content_id,parameters,timeout_seconds,max_retries,record_video,created_at,row_version)
            VALUES ($1,$2,repeat('0',64),'fixture','single','active','maa',$3,'{}',60,0,false,now(),1)")
            .bind(id).bind(id.to_string()).bind(identity).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    let store = Store::new(pool.clone());
    let renamed = store
        .rename_application(app, 1, "  After  ", "rename", correlation)
        .await
        .unwrap();
    assert_eq!(renamed.body["display_name"], "After");
    assert_eq!(renamed.body["row_version"], 2);
    assert!(
        !renamed
            .body
            .as_object()
            .unwrap()
            .contains_key("icon_data_url")
    );
    assert!(
        store
            .rename_application(app, 1, "After", "rename", correlation)
            .await
            .unwrap()
            .replayed
    );
    assert!(matches!(
        store
            .rename_application(app, 1, "After", "stale", correlation)
            .await,
        Err(Error::Detailed {
            code: "stale_application",
            ..
        })
    ));
    assert!(store.application_details(app).await.unwrap()["icon_data_url"].is_string());
    assert_eq!(
        store
            .set_application_icon(app, 2, None, "no icon", correlation)
            .await
            .unwrap()
            .body["row_version"],
        3
    );
    assert!(
        store
            .set_application_icon(app, 2, None, "no icon", correlation)
            .await
            .unwrap()
            .replayed
    );
    assert!(store.application_details(app).await.unwrap()["icon_data_url"].is_null());
    assert_eq!(
        store.application_delete_preview(app).await.unwrap(),
        json!({"script_count":1,"strategy_count":1,
        "device_count":0,"blocking_task_ids":[task],"has_more_blockers":false})
    );
    assert!(matches!(
        store
            .delete_application(app, 3, "delete", correlation)
            .await,
        Err(Error::Detailed {
            code: "application_used_by_tasks",
            ..
        })
    ));
    sqlx::query("UPDATE task_requests SET lifecycle_status='completed' WHERE id=$1")
        .bind(task)
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        store
            .delete_application(app, 3, "delete", correlation)
            .await,
        Err(Error::Domain {
            code: "application_external_reference",
            ..
        })
    ));
    assert_eq!(
        store.application_details(app).await.unwrap()["row_version"],
        3
    );
    sqlx::query("UPDATE maa_scripts SET current_version_id=NULL WHERE id=$1")
        .bind(source)
        .execute(&pool)
        .await
        .unwrap();
    let retired = store
        .delete_application(app, 3, "delete", correlation)
        .await
        .unwrap();
    assert_eq!(retired.status, 204);
    assert!(
        store
            .delete_application(app, 3, "delete", correlation)
            .await
            .unwrap()
            .replayed
    );
    assert!(store.application_details(app).await.is_err());
    assert!(store.script(script).await.is_err());
    assert_eq!(store.version(script, version).await.unwrap()["revision"], 1);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM maa_strategies WHERE id=$1 AND deleted_at IS NOT NULL"
        )
        .bind(strategy)
        .fetch_one(&pool)
        .await
        .unwrap(),
        "retired"
    );
    assert_eq!(sqlx::query_scalar::<_,Value>("SELECT payload FROM outbox_events WHERE aggregate_id=$1 AND event_type='maa.application.retired.v1'")
        .bind(app).fetch_one(&pool).await.unwrap(),json!({"row_version":4,"script_count":1,"strategy_count":1,"application_id":app}));
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn editor_creates_and_replays_a_bound_category_with_its_default_end() {
    let pool = isolated_pool().await;
    let store = Store::new(pool.clone());
    let device = Uuid::new_v4();
    let correlation = Uuid::new_v4();
    let package = format!("com.example.creation{}", device.simple());
    sqlx::query(
        "INSERT INTO target_devices (id,display_name,platform,mode,row_version)
        VALUES ($1,'editor fixture','android','unassigned',1)",
    )
    .bind(device)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        store
            .needs_application_icon(device, &package)
            .await
            .unwrap()
    );
    let icon = vec![137, 80, 78, 71];
    let created = store
        .create_editor_script(
            device,
            &package,
            Some("ignored for new category"),
            Some(icon.clone()),
            "create",
            correlation,
        )
        .await
        .unwrap();
    let app = serde_json::from_value::<Uuid>(created.body["application_id"].clone()).unwrap();
    let start = serde_json::from_value::<Uuid>(created.body["script_id"].clone()).unwrap();
    assert_eq!(created.body["created_category"], true);
    assert_eq!(created.body["script_type"], "module_start");
    assert_eq!(store.script(start).await.unwrap().name, "开始脚本");
    assert!(
        !store
            .needs_application_icon(device, &package)
            .await
            .unwrap()
    );
    let replay = store
        .create_editor_script(
            device,
            &package,
            Some("ignored for new category"),
            None,
            "create",
            correlation,
        )
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.body, created.body);
    assert!(matches!(
        store
            .create_editor_script(device, &package, None, None, "create", correlation)
            .await,
        Err(Error::Domain {
            code: "idempotency_key_conflict",
            ..
        })
    ));
    let library = store.scripts(Scope::Library(app), None, 5).await.unwrap();
    let end = &library["items"][0];
    assert_eq!(end["script_type"], "module_end");
    let end_script = serde_json::from_value::<Uuid>(end["script_id"].clone()).unwrap();
    let version = serde_json::from_value::<Uuid>(end["current_version_id"].clone()).unwrap();
    assert_eq!(
        store.version(end_script, version).await.unwrap()["manifest"]["steps"],
        json!([{"action":"cleanup"}])
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT diagnostic->>'source' FROM maa_script_qualification_receipts
        WHERE script_version_id=$1 AND status='passed'"
        )
        .bind(version)
        .fetch_one(&pool)
        .await
        .unwrap(),
        "editor_category_default_end"
    );
    for (key, expected_name) in [("process 1", "过程脚本"), ("process 2", "过程脚本 2")] {
        let process = store
            .create_editor_script(device, &package, None, Some(vec![1]), key, correlation)
            .await
            .unwrap();
        let script = serde_json::from_value::<Uuid>(process.body["script_id"].clone()).unwrap();
        assert_eq!(process.body["created_category"], false);
        assert_eq!(store.script(script).await.unwrap().name, expected_name);
    }
    assert_eq!(
        sqlx::query_scalar::<_, Vec<u8>>("SELECT icon_png FROM maa_applications WHERE id=$1")
            .bind(app)
            .fetch_one(&pool)
            .await
            .unwrap(),
        icon
    );
    assert_eq!(
        store.scripts(Scope::Drafts(device), None, 5).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}
