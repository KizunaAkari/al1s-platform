use std::collections::BTreeSet;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use serde_json::Value;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::NoSubscriber;
use tracing::{Event, Metadata, Subscriber};
use uuid::Uuid;

use crate::inventory::ComponentInventory;

#[derive(Clone)]
struct CountSql(Arc<AtomicUsize>);

impl Subscriber for CountSql {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "sqlx::query"
    }

    fn new_span(&self, attributes: &Attributes<'_>) -> Id {
        NoSubscriber::new().new_span(attributes)
    }
    fn record(&self, id: &Id, values: &Record<'_>) {
        NoSubscriber::new().record(id, values);
    }
    fn record_follows_from(&self, id: &Id, parent: &Id) {
        NoSubscriber::new().record_follows_from(id, parent);
    }
    fn enter(&self, id: &Id) {
        NoSubscriber::new().enter(id);
    }
    fn exit(&self, id: &Id) {
        NoSubscriber::new().exit(id);
    }

    fn event(&self, event: &Event<'_>) {
        if self.enabled(event.metadata()) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[tokio::test]
#[ignore = "requires the isolated migrated component_test PostgreSQL database"]
async fn two_stable_twenty_terminal_pages_execute_two_sql_statements() {
    let url = std::env::var("AL1S_TEST_DATABASE_URL")
        .expect("AL1S_TEST_DATABASE_URL must point to a migrated component_test database");
    let options = url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse::<PgConnectOptions>()
        .unwrap_or_else(|_| panic!("invalid test PostgreSQL URL"));
    assert_eq!(
        options.get_database(),
        Some("component_test"),
        "required isolated database"
    );
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .test_before_acquire(false)
        .connect_with(options)
        .await
        .unwrap_or_else(|_| panic!("cannot reach isolated component_test"));
    let revisions =
        sqlx::query_scalar::<_, String>("SELECT version_num FROM public.alembic_version")
            .fetch_all(&pool)
            .await
            .expect("apply Alembic to the isolated fixture first");
    assert_eq!(
        revisions.len(),
        1,
        "isolated database must have one Alembic head"
    );

    // Use the migrated schema and indexes. PostgreSQL drops these session-local
    // copies at disconnect. The actual inventory query uses the same identifiers.
    sqlx::raw_sql(
        "CREATE TEMP TABLE terminals (LIKE public.terminals INCLUDING ALL);
         CREATE TEMP TABLE terminal_capability_profiles (LIKE public.terminal_capability_profiles INCLUDING ALL);
         INSERT INTO terminals (id, installation_id, terminal_type, display_name, agent_version,
                                service_status, acceptance_status, row_version, name_version)
             SELECT lpad(to_hex(i), 32, '0')::uuid, gen_random_uuid(), 'linux', 'synthetic',
                    'agent', 'offline', 'accepting', 1, 0 FROM generate_series(1, 2000) i;
         ANALYZE terminals;",
    ).execute(&pool).await.expect("prepare the isolated fixture");

    let inventory = ComponentInventory::new(pool, None);
    let counter = CountSql(Arc::new(AtomicUsize::new(0)));
    let capture = tracing::subscriber::set_default(counter.clone());
    let first = serde_json::to_value(inventory.list(20, None).await.unwrap()).unwrap();
    let cursor = serde_json::from_value::<Uuid>(first["next_cursor"].clone()).unwrap();
    let second = serde_json::to_value(inventory.list(20, Some(cursor)).await.unwrap()).unwrap();
    drop(capture);
    assert_eq!(counter.0.load(Ordering::Relaxed), 2);
    assert_eq!(cursor, Uuid::from_u128(20));
    assert_eq!(second["next_cursor"], Uuid::from_u128(40).to_string());
    assert_eq!(
        terminal_ids(&first),
        (1..=20).map(Uuid::from_u128).collect()
    );
    assert_eq!(
        terminal_ids(&second),
        (21..=40).map(Uuid::from_u128).collect()
    );
}

fn terminal_ids(page: &Value) -> BTreeSet<Uuid> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["target"]["terminal_id"].as_str())
        .map(|value| value.parse().unwrap())
        .collect()
}
