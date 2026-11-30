use super::*;

pub(crate) fn session() -> Session {
    Session {
        session_id: Uuid::new_v4(),
        terminal_id: Uuid::new_v4(),
        device_id: Uuid::new_v4(),
        create_deadline: Utc::now() + TimeDelta::seconds(30),
        status: Status::Active,
        row_version: 2,
        error_code: None,
        ciphertext: None,
        key_id: None,
        instance: Some(Uuid::new_v4()),
    }
}

#[test]
fn stored_editor_connection_is_bound_to_its_session_terminal_and_device() {
    let cipher = SecretCipher::new("fixture-editor-shared-key-of-at-least-32-bytes").unwrap();
    let mut session = session();
    let id = session.session_id;
    let mut connection = Connection::from([
        ("transport".to_owned(), "android-reverse-v1".to_owned()),
        ("scrcpy_version".to_owned(), "3.3.4".to_owned()),
    ]);
    for channel in UPLINKS {
        connection.insert(
            format!("{channel}_ws_url"),
            format!("/api/v1/editor-sessions/{id}/channels/{channel}"),
        );
    }
    let data =
        json!({"identity": [id, session.terminal_id, session.device_id], "connection": connection});
    session.ciphertext = Some(cipher.encrypt(&data.to_string()));
    session.key_id = Some(cipher.key_id.clone());
    assert_eq!(session.open(&cipher).unwrap(), Some(connection));
    let summary = serde_json::to_value(&session).unwrap();
    for field in ["ciphertext", "key_id", "terminal_instance_id", "instance"] {
        assert!(summary.get(field).is_none());
    }
    session.device_id = Uuid::new_v4();
    assert!(matches!(session.open(&cipher), Err(Error::Secret)));
    session.status = Status::Closing;
    assert!(session.open(&cipher).unwrap().is_none());
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_editor_test PostgreSQL database"]
async fn editor_reads_and_idempotent_reports_do_not_wait_for_the_active_row_lock() {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use tokio::time::{Duration, timeout};

    let url = std::env::var("AL1S_EDITOR_TEST_DATABASE_URL")
        .expect("configure an isolated migrated al1s_editor_test database");
    let options: PgConnectOptions = url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse()
        .unwrap_or_else(|_| panic!("invalid editor fixture database URL"));
    assert_eq!(options.get_database(), Some("al1s_editor_test"));
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap_or_else(|_| panic!("cannot reach the isolated editor fixture"));
    let revisions =
        sqlx::query_scalar::<_, String>("SELECT version_num FROM public.alembic_version")
            .fetch_all(&pool)
            .await
            .expect("migrate the isolated editor fixture");
    assert_eq!(revisions.len(), 1);

    let (terminal, device, profile, instance) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let mut setup = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO terminals (id,installation_id,terminal_type,display_name,agent_version,
            service_status,acceptance_status,row_version)
         VALUES ($1,$2,'linux','editor fixture','fixture','online','accepting',1)",
    )
    .bind(terminal)
    .bind(Uuid::new_v4())
    .execute(&mut *setup)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO terminal_capability_profiles (id,terminal_id,revision,schema_version,
            protocol_version,agent_version,os_name,os_version,architecture,cpu_cores,
            memory_bytes,storage_available_bytes,low_resource,provider_keys,details,manifest_hash)
         VALUES ($1,$2,1,1,1,'fixture','linux','fixture','aarch64',4,2147483648,2147483648,
            false,'[\"editor-session-v1\"]','{}',repeat('a',64))",
    )
    .bind(profile)
    .bind(terminal)
    .execute(&mut *setup)
    .await
    .unwrap();
    sqlx::query("UPDATE terminals SET current_capability_profile_id=$2 WHERE id=$1")
        .bind(terminal)
        .bind(profile)
        .execute(&mut *setup)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO target_devices (id,display_name,platform,mode,managing_terminal_id,row_version)
         VALUES ($1,'editor fixture','android','mounted',$2,1)",
    )
    .bind(device)
    .bind(terminal)
    .execute(&mut *setup)
    .await
    .unwrap();
    setup.commit().await.unwrap();

    let config = Config::new("fixture-editor-key-of-at-least-32-bytes", "", "").unwrap();
    let store = Store::new(pool.clone(), &config);
    let key = Uuid::new_v4();
    let pending = store.create(device, key).await.unwrap();
    let id = pending.session_id;
    assert_eq!(store.create(device, key).await.unwrap().session_id, id);
    assert!(matches!(
        store.create(device, Uuid::new_v4()).await,
        Err(Error::Conflict("editor_device_busy", _))
    ));
    let token = "a".repeat(32);
    let connection = Connection::from([
        ("transport".to_owned(), "scrcpy-managed-v1".to_owned()),
        ("scrcpy_version".to_owned(), "3.3.4".to_owned()),
        ("session_token".to_owned(), token.clone()),
        (
            "video_ws_url".to_owned(),
            format!("wss://terminal.invalid/scrcpy/{token}/video"),
        ),
        (
            "control_ws_url".to_owned(),
            format!("wss://terminal.invalid/scrcpy/{token}/control"),
        ),
    ]);
    let active = store
        .report(
            id,
            terminal,
            instance,
            Status::Active,
            Some(connection.clone()),
        )
        .await
        .unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM interactive_sessions WHERE id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let (current, detail, replay) = timeout(Duration::from_secs(2), async {
        tokio::join!(
            store.current(device),
            store.detail(id),
            store.report(
                id,
                terminal,
                instance,
                Status::Active,
                Some(connection.clone())
            ),
        )
    })
    .await
    .expect("read and report replay must complete while the row is locked");
    assert_eq!(current.unwrap().unwrap().row_version, active.row_version);
    let (detail, opened) = detail.unwrap();
    assert_eq!(detail.row_version, active.row_version);
    assert_eq!(opened, Some(connection.clone()));
    assert_eq!(replay.unwrap().row_version, active.row_version);
    blocker.rollback().await.unwrap();
    assert!(store.close(id).await.unwrap().status == Status::Closing);
    assert!(
        store
            .report(id, terminal, instance, Status::Closed, None)
            .await
            .unwrap()
            .status
            == Status::Closed
    );
    assert!(
        store
            .report(id, terminal, instance, Status::Active, Some(connection))
            .await
            .unwrap()
            .status
            == Status::Closed
    );
    assert!(store.list_terminal(terminal, 20).await.unwrap().is_empty());
}
