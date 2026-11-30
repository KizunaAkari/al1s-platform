use super::*;

fn path(kind: Kind, now: DateTime<Utc>, providers: &[&str]) -> Path {
    Path {
        terminal: Uuid::new_v4(),
        kind,
        instance: Uuid::new_v4(),
        observed: now,
        heartbeat: now,
        ready_count: 2,
        control_ready: true,
        protocol: 1,
        providers: providers.iter().map(|s| s.to_string()).collect(),
    }
}

fn authority(paths: Vec<Path>) -> State {
    let holder = paths[0].terminal;
    let a = Authority {
        device_id: Uuid::new_v4(),
        holder_terminal_id: Some(holder),
        instance_id: Some(paths[0].instance),
        requested_terminal_id: None,
        generation: 1,
        state: Phase::Active,
        require_ocr: false,
    };
    State {
        authority: a,
        before: a,
        manager: Some(holder),
        paths,
        pending_control: false,
        editor_open: false,
        pending_editor_same_holder: false,
    }
}

#[test]
fn prefers_fresh_qualified_linux_path_and_rejects_future_or_stale_claims() {
    let now = Utc::now();
    let mut paths = [
        path(Kind::Android, now, &["maa", "ocr"]),
        path(Kind::Linux, now, &["maa"]),
    ];
    assert_eq!(choose(&paths, now, |_| true).unwrap().kind, Kind::Linux);
    let has_ocr = |path: &Path| path.providers.contains(&"ocr".to_owned());
    assert_eq!(choose(&paths, now, has_ocr).unwrap().kind, Kind::Android);
    paths[1].heartbeat = now - TimeDelta::seconds(91);
    assert_eq!(choose(&paths, now, |_| true).unwrap().kind, Kind::Android);
    paths[0].observed = now + TimeDelta::seconds(11);
    assert!(choose(&paths, now, |_| true).is_none());
    paths[0].observed = now + TimeDelta::seconds(10);
    assert_eq!(choose(&paths, now, |_| true).unwrap().kind, Kind::Android);
    paths[0].observed = now - TimeDelta::seconds(31);
    assert!(choose(&paths, now, |_| true).is_none());
}

#[test]
fn handoff_requires_the_exact_old_generation_and_waits_for_work_and_editor_release() {
    let now = Utc::now();
    let mut state = authority(vec![
        path(Kind::Android, now, &["maa"]),
        path(Kind::Linux, now, &["maa"]),
    ]);
    let (old, next) = (state.paths[0].terminal, state.paths[1].terminal);
    let (instance, next_instance) = (state.paths[0].instance, state.paths[1].instance);
    assert!(matches!(
        state.request(old, 1, now),
        Err(Error::Conflict("path_not_preferred", _))
    ));
    assert!(matches!(
        state.request(next, 2, now),
        Err(Error::Conflict("stale_path_generation", _))
    ));
    state.pending_control = true;
    assert!(matches!(
        state.request(next, 1, now),
        Err(Error::Conflict("outstanding_control", _))
    ));
    state.pending_control = false;
    state.request(next, 1, now).unwrap();
    assert_eq!(state.authority.state, Phase::Releasing);
    let mut release = Observation {
        device_id: state.authority.device_id,
        instance_id: instance,
        control_ready: false,
        release_generation: Some(2),
        released_previous_instance_id: None,
    };
    state.advance(release, old, now);
    assert!(state.outcome(release, old, now).release_requested);
    assert!(!state.outcome(release, old, now).input_granted);
    release.release_generation = Some(1);
    state.editor_open = true;
    state.advance(release, old, now);
    assert_eq!(state.authority.holder_terminal_id, Some(old));
    state.editor_open = false;
    state.pending_control = true;
    state.advance(release, old, now);
    assert_eq!(state.authority.holder_terminal_id, Some(old));
    state.pending_control = false;
    state.advance(release, old, now);
    assert_eq!(state.authority.holder_terminal_id, Some(next));
    assert_eq!(state.authority.instance_id, Some(next_instance));
    assert_eq!(state.authority.generation, 2);
    state.advance(release, old, now);
    assert_eq!(state.authority.generation, 2);
}

#[test]
fn restarted_holder_and_scheduler_ocr_share_the_persisted_generation() {
    let now = Utc::now();
    let mut state = authority(vec![
        path(Kind::Linux, now, &["maa"]),
        path(Kind::Android, now, &["maa", "ocr"]),
    ]);
    let terminal = state.paths[0].terminal;
    let old = state.paths[0].instance;
    let new = Uuid::new_v4();
    state.paths[0].instance = new;
    let mut replaced = Observation {
        device_id: state.authority.device_id,
        instance_id: new,
        control_ready: true,
        release_generation: Some(1),
        released_previous_instance_id: Some(Uuid::new_v4()),
    };
    state.advance(replaced, terminal, now);
    assert_eq!(state.authority.instance_id, Some(old));
    assert!(!state.outcome(replaced, terminal, now).input_granted);
    replaced.released_previous_instance_id = Some(old);
    state.pending_editor_same_holder = true;
    state.editor_open = true;
    state.advance(replaced, terminal, now);
    assert_eq!(state.authority.instance_id, Some(new));
    assert_eq!(state.authority.generation, 2);
    assert!(state.outcome(replaced, terminal, now).input_granted);
    state.editor_open = false;
    state.qualify(&BTreeSet::from(["ocr", "maa"]), now);
    assert!(state.authority.require_ocr);
    assert_eq!(state.authority.state, Phase::Releasing);
    assert_eq!(
        state.authority.requested_terminal_id,
        Some(state.paths[1].terminal)
    );
}

#[tokio::test]
async fn device_path_routes_require_the_correct_role_before_touching_postgres() {
    use crate::http::{AdminSessions, RequestId, device_path_routes};
    use axum::{
        Extension,
        body::Body,
        http::{Method, Request},
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture@127.0.0.1:1/fixture")
        .unwrap();
    let router = device_path_routes(pool, Arc::new(AdminSessions::new("fixture", false, vec![])))
        .layer(Extension(RequestId("fixture".parse().unwrap())));
    let device = Uuid::new_v4();
    let terminal = Uuid::new_v4();
    let view = format!("/api/v1/target-devices/{device}/paths");
    let handoff = format!("{view}/handoff");
    let observations = serde_json::json!({"items":[{"device_id":device,"instance_id":Uuid::new_v4(),"control_ready":true}]});
    let request = serde_json::json!({"target_terminal_id":terminal,"expected_generation":1});
    for (method, uri, body, csrf, status) in [
        (Method::GET, view, Body::empty(), false, 401),
        (
            Method::POST,
            handoff.clone(),
            Body::from(request.to_string()),
            false,
            403,
        ),
        (
            Method::POST,
            handoff,
            Body::from(request.to_string()),
            true,
            401,
        ),
        (
            Method::POST,
            "/api/v1/terminal/device-paths/observations".into(),
            Body::from(observations.to_string()),
            false,
            401,
        ),
    ] {
        let mut builder = Request::builder()
            .uri(uri)
            .method(method)
            .header("content-type", "application/json");
        if csrf {
            builder = builder.header("x-al1s-csrf", "1");
        }
        let response = router
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn postgres_transfer_commits_device_and_authority_only_after_matching_release() {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    let url = std::env::var("AL1S_TEST_DATABASE_URL").expect("configure al1s_execution_test");
    let options = url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse::<PgConnectOptions>()
        .unwrap_or_else(|_| panic!("invalid terminal fixture database URL"));
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap_or_else(|_| panic!("cannot reach isolated device-path fixture"));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT version_num FROM public.alembic_version")
            .fetch_all(&pool)
            .await
            .unwrap()
            .len(),
        1
    );
    let (linux, android, device) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (linux_instance, android_instance) = (Uuid::new_v4(), Uuid::new_v4());
    let mut tx = pool.begin().await.unwrap();
    for (id, kind) in [(linux, "linux"), (android, "android")] {
        sqlx::query(
            "INSERT INTO terminals (id,installation_id,terminal_type,display_name,agent_version,
                service_status,acceptance_status,last_seen_at,row_version)
             VALUES ($1,gen_random_uuid(),$2,'device path fixture','fixture','online','accepting',now(),1)",
        ).bind(id).bind(kind).execute(&mut *tx).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO target_devices (id,display_name,platform,mode,managing_terminal_id,row_version)
         VALUES ($1,'path fixture','android','standalone',$2,1)",
    ).bind(device).bind(android).execute(&mut *tx).await.unwrap();
    for (owner, source) in [(android, "apk_installation"), (linux, "adb_serial")] {
        sqlx::query(
            "INSERT INTO target_device_identifiers (id,target_device_id,source_terminal_id,source_type,
                identifier_digest,display_hint,row_version)
             VALUES (gen_random_uuid(),$1,$2,$3,$4,'fixture',1)",
        ).bind(device).bind(owner).bind(source).bind(format!("{}{}",device.simple(),owner.simple()))
            .execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    let store = Store::new(pool.clone());
    let observation = |instance_id| Observation {
        device_id: device,
        instance_id,
        control_ready: true,
        release_generation: None,
        released_previous_instance_id: None,
    };
    let mut apk = observation(android_instance);
    let mounted = observation(linux_instance);
    for (terminal, item) in [
        (android, apk),
        (android, apk),
        (linux, mounted),
        (linux, mounted),
    ] {
        store.observe(terminal, vec![item]).await.unwrap();
    }
    let release = store.observe(android, vec![apk]).await.unwrap().remove(0);
    assert!(release.release_requested);
    assert_eq!(
        store.view(device).await.unwrap().holder_terminal_id,
        Some(android)
    );
    apk.control_ready = false;
    apk.release_generation = Some(release.generation + 1);
    assert_eq!(
        store.observe(android, vec![apk]).await.unwrap()[0].state,
        Phase::Releasing
    );
    apk.release_generation = Some(release.generation);
    let accepted = store.observe(android, vec![apk]).await.unwrap().remove(0);
    assert_eq!(accepted.holder_terminal_id, Some(linux));
    assert_eq!(accepted.holder_instance_id, Some(linux_instance));
    assert_eq!(accepted.generation, release.generation + 1);
    let manager = sqlx::query_as::<_, (Uuid, String, i32)>(
        "SELECT managing_terminal_id,mode,row_version FROM target_devices WHERE id=$1",
    )
    .bind(device)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(manager, (linux, "mounted".to_owned(), 3));
    let target = crate::target_devices::Store::new(pool.clone());
    assert!(matches!(
        target
            .set_mode(
                device,
                3,
                crate::target_devices::Mode::Unassigned,
                None,
                Uuid::new_v4()
            )
            .await,
        Err(crate::terminals::Error::Conflict(
            "target_control_pending",
            _
        ))
    ));
    let events=sqlx::query_scalar::<_,i64>(
        "SELECT count(*) FROM outbox_events o JOIN audit_logs a ON a.correlation_id=o.correlation_id
         WHERE o.aggregate_id=$1 AND o.event_type='target_device.authority_changed.v1'
           AND a.action='target_device.authority.change'",
    ).bind(device).fetch_one(&pool).await.unwrap();
    assert_eq!(events, 3);
}
