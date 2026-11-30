use chrono::TimeDelta;
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use super::*;

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn scheduling_requests_are_idempotent_and_operator_controls_preserve_history() {
    let url = std::env::var("AL1S_TEST_DATABASE_URL")
        .expect("configure the isolated scheduling database");
    let options = url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse::<PgConnectOptions>()
        .unwrap_or_else(|_| panic!("invalid isolated scheduling fixture URL"));
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap_or_else(|_| panic!("cannot reach isolated scheduling database"));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT version_num FROM public.alembic_version")
            .fetch_all(&pool)
            .await
            .unwrap()
            .len(),
        1
    );
    let blob = Uuid::new_v4();
    let record = Uuid::new_v4();
    let correlation = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO blob_objects (id,sha256,size_bytes,media_type,object_key,status,row_version,ready_at)
         VALUES ($1,$2,1,'image/png',$3,'ready',1,now())",
    ).bind(blob).bind(format!("{}{}",blob.simple(),record.simple())).bind(format!("fixture/{blob}"))
        .execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO lineup_recognitions (id,blob_id,name,width,height,catalog_version,created_at,row_version)
         VALUES ($1,$2,'fixture',1,1,'fixture',now(),1)",
    ).bind(record).bind(blob).execute(&pool).await.unwrap();
    let store = Store::new(pool.clone());
    let command = json!({"idempotency_key":Uuid::new_v4().to_string(),"name":"single","task_type":"single",
        "source_module":"lineup","logical_content_id":record.to_string()});
    let input = || serde_json::from_value(command.clone()).unwrap();
    let (first, second) = tokio::join!(
        store.create(input(), correlation),
        store.create(input(), correlation)
    );
    let first = first.unwrap();
    assert_eq!(first, second.unwrap());
    let id: Uuid = serde_json::from_value(first["task_id"].clone()).unwrap();
    assert!(matches!(
        store.delete_history(id, 1, correlation).await,
        Err(Error::Conflict("active_task_delete_forbidden", _))
    ));
    let cancelled = store.cancel_task(id, 1, correlation).await.unwrap();
    assert_eq!(cancelled["lifecycle_status"], "cancelled");
    assert_eq!(cancelled["pending_terminal_ack"], false);
    assert!(matches!(
        store.cancel_task(id, 1, correlation).await,
        Err(Error::Conflict("stale_task_version", _))
    ));
    store.delete_history(id, 2, correlation).await.unwrap();
    assert!(matches!(
        store.task(id).await,
        Err(Error::Missing("task_not_found", _))
    ));
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM plan_occurrences WHERE task_request_id=$1"
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap(),
        "cancelled"
    );

    let day = Utc::now().date_naive() + TimeDelta::days(1);
    let input=serde_json::from_value(json!({"idempotency_key":Uuid::new_v4().to_string(),"name":"timed",
        "task_type":"timed","source_module":"lineup","logical_content_id":record.to_string(),
        "timed":{"timezone":"UTC","start_date":day,"end_date":day,"daily_times":["01:00","02:00"]}})).unwrap();
    let created = store.create(input, correlation).await.unwrap();
    let schedule = serde_json::from_value(created["schedule_id"].clone()).unwrap();
    let page = store
        .occurrences(schedule, None, 1, Scope::Current)
        .await
        .unwrap();
    assert_eq!(page.items[0]["display_ordinal"], 1);
    let page = store
        .occurrences(schedule, page.next_cursor.as_deref(), 1, Scope::Current)
        .await
        .unwrap();
    assert_eq!(page.items[0]["display_ordinal"], 2);
    let changed = store
        .revise(
            schedule,
            serde_json::from_value(json!({"expected_version":1,"start_date":day,
        "end_date":day,"daily_times":["02:00","03:00"]}))
            .unwrap(),
            correlation,
        )
        .await
        .unwrap();
    assert_eq!(changed["revision"], 2);
    assert_eq!(changed["retained_occurrences"], 1);
    let cancelled = store
        .occurrences(schedule, None, 10, Scope::History)
        .await
        .unwrap();
    assert_eq!(cancelled.items.len(), 1);
    assert_eq!(cancelled.items[0]["history_ordinal"], 1);
    assert!(cancelled.items[0]["display_ordinal"].is_null());
    assert_eq!(
        store
            .change_schedule(schedule, 2, ScheduleAction::Pause, correlation)
            .await
            .unwrap()["status"],
        "paused"
    );
    assert_eq!(
        store
            .change_schedule(schedule, 3, ScheduleAction::Resume, correlation)
            .await
            .unwrap()["status"],
        "active"
    );
    assert_eq!(
        store
            .change_schedule(schedule, 4, ScheduleAction::Terminate, correlation)
            .await
            .unwrap()["status"],
        "terminated"
    );
}
