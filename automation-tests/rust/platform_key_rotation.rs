use super::*;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL fixture"]
async fn rotation_fence_blocks_concurrent_start_and_rejects_old_platform_keys() {
    let options: PgConnectOptions = std::env::var("AL1S_TEST_DATABASE_URL")
        .unwrap()
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse()
        .unwrap();
    assert_eq!(options.get_host(), "127.0.0.1");
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .unwrap();
    let id = Uuid::new_v4();
    let bot = Uuid::new_v4();
    let channel = Uuid::new_v4();
    let old = "c1655e5351ca3f5a";
    let next = "3ad3f85a81e978d0";
    sqlx::query(
        "INSERT INTO encrypted_secrets(id,purpose,ciphertext,key_id,row_version)
         VALUES($1,'fixture-platform','fixture',$2,1),($3,'fixture-bot','fixture','other-owner',1)",
    )
    .bind(id)
    .bind(old)
    .bind(bot)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO notification_channels(id,kind,name,enabled,settings,secret_id,row_version)
         VALUES($1,'smtp',$1::uuid::text,true,'{}',$2,1)",
    )
    .bind(channel)
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();

    let mut maintenance = PgConnection::connect_with(&options).await.unwrap();
    let exclusive = "SELECT pg_try_advisory_lock(hashtextextended('al1s-platform-key-rotation',0))";
    let release = "SELECT pg_advisory_unlock(hashtextextended('al1s-platform-key-rotation',0))";
    let deadline = Duration::from_secs(3);
    assert!(
        sqlx::query_scalar::<_, bool>(exclusive)
            .fetch_one(&mut maintenance)
            .await
            .unwrap()
    );
    assert!(acquire(&pool, deadline, old).await.unwrap().is_none());
    assert!(
        sqlx::query_scalar::<_, bool>(release)
            .fetch_one(&mut maintenance)
            .await
            .unwrap()
    );

    let mut writer = acquire(&pool, deadline, old).await.unwrap().unwrap();
    assert!(check(&mut writer, deadline).await.is_ok());
    assert!(
        !sqlx::query_scalar::<_, bool>(exclusive)
            .fetch_one(&mut maintenance)
            .await
            .unwrap()
    );
    writer.close().await.unwrap();

    sqlx::query("UPDATE encrypted_secrets SET key_id=$2 WHERE id=$1")
        .bind(id)
        .bind(next)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        acquire(&pool, deadline, old).await.err(),
        Some("platform encryption key differs from stored ciphertext")
    );
    acquire(&pool, deadline, next)
        .await
        .unwrap()
        .unwrap()
        .close()
        .await
        .unwrap();
    sqlx::query("DELETE FROM notification_channels WHERE id=$1")
        .bind(channel)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM encrypted_secrets WHERE id IN ($1,$2)")
        .bind(id)
        .bind(bot)
        .execute(&pool)
        .await
        .unwrap();
}
