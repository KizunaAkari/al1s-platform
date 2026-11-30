use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use super::*;

#[test]
fn single_step_definition_is_byte_compatible_with_python() {
    let mut value = json!({"revision_id":"candidate-version:fixture","schema_version":1,"manifest_hash":"fixture",
       "capability_requirements":{"requires_target_device":true},"blobs":[],
       "manifest":{"entry_definition_key":"recovery:fixture","definitions":{
          "recovery:fixture":{"script_name":"候选","cleanup_on_finish":true,"steps":[
            {"step_index":1},{"step_index":2,"wrappers":[
              {"kind":"conditional_skip","parameters":{"skip_to_step_index":3,"threshold":0.8}},
              {"kind":"other","parameters":{"value":"消息"}}]},{"step_index":3}],
            "independent_rules":[{"name":"matching","step_indexes":[2]},{"name":"other","step_indexes":[1,3]},
              {"name":"interval","from_step_index":1,"through_step_index":2}]}}}});
    let original = value.clone();
    select_step(&mut value, 2).unwrap();
    assert_eq!(value["manifest"]["debug_step_number"], 2);
    assert_eq!(
        value["manifest"]["definitions"]["recovery:fixture"]["cleanup_on_finish"],
        false
    );
    assert!(value["manifest"]["definitions"]["recovery:fixture"]["steps"][0]["wrappers"][0]["parameters"]
        .get("skip_to_step_index").is_none());
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut process = Command::new(python)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args([
            "-c",
            r#"
import json,sys
from al1s.execution.scheduling_types import CapabilityRequirements, ResolvedExecutionDefinition
from al1s.maa.single_step import select_step
raw=json.loads(sys.stdin.buffer.read())
raw["capability_requirements"]=CapabilityRequirements(**raw["capability_requirements"])
value=select_step(ResolvedExecutionDefinition(**raw),2)
print(json.dumps([value.manifest,value.manifest_hash]))
"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    process
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&original).unwrap())
        .unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!([value["manifest"], value["manifest_hash"]])
    );
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn candidate_gate_claim_stop_and_result_are_bound_to_one_session() {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    let url = std::env::var("AL1S_TEST_DATABASE_URL")
        .expect("configure the isolated quick-test database");
    let options = url
        .replacen("postgresql+psycopg://", "postgresql://", 1)
        .parse::<PgConnectOptions>()
        .unwrap_or_else(|_| panic!("invalid isolated quick-test DB URL"));
    assert_eq!(options.get_database(), Some("al1s_execution_test"));
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap_or_else(|_| panic!("cannot reach isolated quick-test DB"));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT version_num FROM public.alembic_version")
            .fetch_all(&pool)
            .await
            .unwrap()
            .len(),
        1
    );
    let [app, script, version, terminal, target, correlation] =
        std::array::from_fn::<_, 6, _>(|_| Uuid::new_v4());
    let manifest = json!({"version":2,"script_type":"module_process",
        "target":{"application_package":"com.example.game","screen_size":{"width":1080,"height":1920}},"cleanup_on_finish":false,
        "steps":[{"action":"wait","seconds":1},{"action":"tap","x":100,"y":200}]});
    let hash = al1s_maa::manifest_hash(&manifest);
    let mut t = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO terminals (id,installation_id,terminal_type,display_name,service_status,
       acceptance_status,agent_version,row_version) VALUES ($1,gen_random_uuid(),'linux','quick fixture','online','accepting','fixture',1)")
        .bind(terminal).execute(&mut *t).await.unwrap();
    sqlx::query("INSERT INTO target_devices (id,display_name,platform,mode,managing_terminal_id,row_version)
        VALUES ($1,'quick fixture','android','mounted',$2,1)").bind(target).bind(terminal).execute(&mut *t).await.unwrap();
    sqlx::query("INSERT INTO maa_applications (id,package_name,display_name,created_at,updated_at,row_version)
        VALUES ($1,'com.example.game','quick fixture',now(),now(),1)").bind(app).execute(&mut *t).await.unwrap();
    sqlx::query(
        "INSERT INTO maa_application_devices (id,application_id,device_id,package_name,created_at)
        VALUES (gen_random_uuid(),$1,$2,'com.example.game',now())",
    )
    .bind(app)
    .bind(target)
    .execute(&mut *t)
    .await
    .unwrap();
    sqlx::query("INSERT INTO maa_scripts (id,application_id,name,normalized_name,script_type,status,created_at,updated_at,row_version)
        VALUES ($1,$2,'quick fixture','quick fixture','module_process','validation_pending',now(),now(),1)")
        .bind(script).bind(app).execute(&mut *t).await.unwrap();
    sqlx::query("INSERT INTO maa_script_versions (id,script_id,revision,schema_version,manifest_hash,manifest,created_at)
        VALUES ($1,$2,1,2,$3,$4,now())").bind(version).bind(script).bind(hash).bind(manifest)
        .execute(&mut *t).await.unwrap();
    sqlx::query("UPDATE maa_scripts SET candidate_version_id=$2 WHERE id=$1")
        .bind(script)
        .bind(version)
        .execute(&mut *t)
        .await
        .unwrap();
    t.commit().await.unwrap();
    let store = Store::new(pool.clone());
    let issue = || Issue {
        candidate_version_id: version,
        terminal_id: terminal,
        target_device_id: target,
        ttl_seconds: 900,
        step_number: Some(2),
    };
    assert!(matches!(
        store.issue(script, issue(), "fixture").await,
        Err(Error::Domain {
            code: "maa_candidate_static_check_required",
            ..
        })
    ));
    let checked = store
        .static_check(
            script,
            StaticInput {
                candidate_version_id: version,
            },
            "check",
            correlation,
        )
        .await
        .unwrap();
    assert_eq!(
        checked["status"], "passed",
        "static check report: {checked}"
    );
    assert_eq!(
        checked,
        store
            .static_check(
                script,
                StaticInput {
                    candidate_version_id: version
                },
                "check",
                correlation
            )
            .await
            .unwrap()
    );
    let issued = store.issue(script, issue(), "fixture").await.unwrap();
    assert_eq!(
        issued,
        store.issue(script, issue(), "fixture").await.unwrap()
    );
    let session = serde_json::from_value(issued["session_id"].clone()).unwrap();
    assert!(matches!(
        store.claim(session, Uuid::new_v4()).await,
        Err(Error::Domain {
            code: "quick_test_session_not_found",
            ..
        })
    ));
    let claimed = store.claim(session, terminal).await.unwrap();
    assert_eq!(claimed, store.claim(session, terminal).await.unwrap());
    assert_eq!(
        claimed["definition"]["canonical_manifest"],
        al1s_maa::canonical_json(&issued["definition"]["manifest"])
    );
    assert_eq!(
        store.stop(script, session).await.unwrap()["status"],
        "claimed"
    );
    assert_eq!(
        store.control(session, terminal).await.unwrap()["cancel_requested"],
        true
    );
    let events = || {
        serde_json::from_value::<Vec<EventInput>>(json!([
            {"sequence":1,"kind":"started","created_at":Utc::now()},
            {"sequence":2,"kind":"step_started","step_number":1,"created_at":Utc::now()}
        ]))
        .unwrap()
    };
    assert_eq!(
        store.add_events(session, terminal, events()).await.unwrap()["last_sequence"],
        2
    );
    assert_eq!(
        store.add_events(session, terminal, events()).await.unwrap()["last_sequence"],
        2
    );
    let output = |definition_hash: Value| {
        serde_json::from_value(json!({"session_id":session,"candidate_version_id":version,
        "candidate_manifest_hash":issued["candidate_manifest_hash"],"definition_hash":definition_hash,
        "executor_version":"fixture","passed":false,"error_code":"execution_cancelled"})).unwrap()
    };
    assert!(matches!(
        store
            .result(
                script,
                terminal,
                output(json!("0".repeat(64))),
                "result",
                correlation
            )
            .await,
        Err(Error::Domain {
            code: "quick_test_identity_mismatch",
            ..
        })
    ));
    let next = || output(claimed["session"]["definition_hash"].clone());
    let (first, second) = tokio::join!(
        store.result(script, terminal, next(), "result", correlation),
        store.result(script, terminal, next(), "result", correlation)
    );
    let first = first.unwrap();
    assert_eq!(first, second.unwrap());
    assert_eq!(first["qualification_status"], "failed");
    assert_eq!(
        store.detail(script, session).await.unwrap()["step_number"],
        2
    );
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM maa_script_qualification_receipts WHERE script_version_id=$1 AND kind='step_test'")
        .bind(version).fetch_one(&pool).await.unwrap(),1);
    assert_eq!(
        store.events(script, session, 1, 10).await.unwrap()["items"][0]["sequence"],
        2
    );
}
